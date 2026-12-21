//! Non-blocking background render jobs running in isolated Blender workers
//! from a checkpoint copy of the active scene, keeping the editing session free.
//!
//! A worker is a background Blender that loads the bridge module and runs
//! the same render code as action=run (`bmcp_bridge.render_job`). It prints
//! one `BMCP_EVENT {json}` line per cell state change; Blender's own render
//! log (`Sample n/N`) gives the fraction of the cell that is rendering.

use crate::sessions::find_blender;
use anyhow::{Context, bail};
use bmcp_proto::RenderArgs;
use bmcp_proto::files;
use bmcp_proto::render::sample_progress;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Prefix of the worker's machine-readable lines (see the bridge's render op).
const EVENT_PREFIX: &str = "BMCP_EVENT ";

/// Environment variable with the free space (GB) `start` needs on the
/// output's file system.
pub const MIN_FREE_ENV: &str = "BMCP_MIN_FREE_GB";
pub const DEFAULT_MIN_FREE_GB: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

/// One camera or viewpoint of a job.
#[derive(Debug, Clone, Default)]
pub struct Cell {
    pub camera: String,
    pub viewpoint: Option<String>,
    /// pending, running, succeeded, skipped, failed or cancelled.
    pub state: String,
    /// The planned output, replaced by the written one.
    pub output: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub elapsed_s: Option<f64>,
    /// Fraction of the cell done while running: `Sample n/N`, and for an
    /// animation the frames finished before the one rendering.
    pub fraction: f64,
    /// Fraction of the frame rendering now, from `Sample n/N`.
    sample: f64,
    /// Frames finished and in all, for an animation.
    pub frames_done: Option<u64>,
    pub frames_total: Option<u64>,
    /// What could not be done as asked (a pass the render result lacks).
    pub warnings: Vec<String>,
    /// Pass PNGs, passes EXR and exposure variants written next to the output.
    pub files: Vec<Value>,
    /// A PNG of the beauty when the output itself is EXR or TIFF.
    pub preview: Option<String>,
    pub error: Option<String>,
}

impl Cell {
    fn finished(&self) -> bool {
        matches!(
            self.state.as_str(),
            "succeeded" | "skipped" | "failed" | "cancelled"
        )
    }

    /// The fraction of the cell done, from what the worker last said.
    fn compose(&self) -> f64 {
        if self.finished() {
            return 1.0;
        }
        match self.frames_total {
            Some(total) if total > 0 => {
                ((self.frames_done.unwrap_or(0) as f64 + self.sample) / total as f64).min(1.0)
            }
            _ => self.sample,
        }
    }

    fn to_json(&self) -> Value {
        let mut v = json!({
            "camera": self.camera,
            "viewpoint": self.viewpoint,
            "state": self.state,
            "output": self.output,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "elapsed_s": self.elapsed_s,
            "files": self.files,
            "error": self.error,
        });
        if let Some(total) = self.frames_total {
            v["frames"] = json!({"done": self.frames_done.unwrap_or(0), "total": total});
        }
        if !self.warnings.is_empty() {
            v["warnings"] = json!(self.warnings);
        }
        v
    }
}

pub struct JobRecord {
    pub id: String,
    /// Pid of the Blender whose scene this job renders.
    pub instance: Option<u32>,
    pub state: JobState,
    pub output: PathBuf,
    pub engine: Option<String>,
    pub samples: Option<u32>,
    pub resolution: Option<[u32; 2]>,
    pub camera: Option<String>,
    pub started: Instant,
    pub elapsed_s: Option<f64>,
    pub size_bytes: Option<u64>,
    pub exit_code: Option<i32>,
    pub log_tail: Vec<String>,
    pub cells: Vec<Cell>,
    pub output_dir: Option<String>,
    /// The worker's error message, when it reported one.
    pub error: Option<String>,
    /// The worker's final reply data (legend, light groups, ...).
    pub result: Option<Value>,
    /// The animation's [start, end, step], to find its first frame.
    pub frames: Option<[i32; 3]>,
    /// The worker's last progress message.
    pub message: Option<String>,
    /// What could not be done as asked: passes this Blender lacks, an
    /// unknown amount of free space, an unreadable BMCP_MIN_FREE_GB.
    pub warnings: Vec<String>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl JobRecord {
    /// Refuses a call that names another instance than the job's.
    fn owned_by(&self, instance: Option<u32>) -> anyhow::Result<()> {
        match (instance, self.instance) {
            (Some(asked), Some(owner)) if asked != owner => bail!(
                "render job '{}' belongs to instance {owner}, not {asked}",
                self.id
            ),
            _ => Ok(()),
        }
    }

    pub fn elapsed(&self) -> f64 {
        self.elapsed_s
            .unwrap_or_else(|| self.started.elapsed().as_secs_f64())
    }

    /// (finished cells, total, overall fraction).
    pub fn progress(&self) -> (usize, usize, f64) {
        let total = self.cells.len();
        let done = self.cells.iter().filter(|c| c.finished()).count();
        let running: f64 = self
            .cells
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| c.fraction)
            .sum();
        let fraction = if total == 0 {
            0.0
        } else {
            ((done as f64 + running) / total as f64).min(1.0)
        };
        (done, total, fraction)
    }

    pub fn to_json(&self) -> Value {
        let (done, total, fraction) = self.progress();
        let running = self
            .cells
            .iter()
            .find(|c| c.state == "running")
            .map(|c| json!({"camera": c.camera, "fraction": round3(c.fraction)}));
        let mut v = json!({
            "job_id": self.id,
            "state": self.state.as_str(),
            "output": self.output.to_string_lossy(),
            "engine": self.engine,
            "samples": self.samples,
            "resolution": self.resolution,
            "camera": self.camera,
            "elapsed_s": (self.elapsed() * 100.0).round() / 100.0,
            "size_bytes": self.size_bytes,
            "exit_code": self.exit_code,
            "log_tail": self.log_tail,
            "cells": self.cells.iter().map(Cell::to_json).collect::<Vec<_>>(),
            "progress": {"done": done, "total": total, "fraction": round3(fraction)},
            "running": running,
            "output_dir": self.output_dir,
            "error": self.error,
        });
        if let Some(m) = &self.message {
            v["progress"]["message"] = json!(m);
        }
        let warnings = self.all_warnings();
        if !warnings.is_empty() {
            v["warnings"] = json!(warnings);
        }
        if let Some(result) = &self.result {
            for key in [
                "legend",
                "light_groups",
                "passes",
                "pass_format",
                "exposures",
            ] {
                if let Some(x) = result.get(key) {
                    v[key] = x.clone();
                }
            }
        }
        v
    }

    /// The job's warnings and those of its cells, without repeats.
    fn all_warnings(&self) -> Vec<String> {
        let mut all = self.warnings.clone();
        for c in &self.cells {
            for w in &c.warnings {
                let w = if self.cells.len() > 1 {
                    format!("{}: {w}", c.camera)
                } else {
                    w.clone()
                };
                if !all.contains(&w) {
                    all.push(w);
                }
            }
        }
        all
    }

    /// Reads one line of worker output. Returns false when it is plain log.
    fn apply_line(&mut self, line: &str) -> bool {
        // Other output on the same pipe can precede an event on its line.
        if let Some(at) = line.find(EVENT_PREFIX) {
            if let Ok(event) = serde_json::from_str::<Value>(&line[at + EVENT_PREFIX.len()..]) {
                self.apply_event(&event);
            }
            return true;
        }
        if let Some((n, total)) = sample_progress(line)
            && let Some(cell) = self.cells.iter_mut().find(|c| c.state == "running")
        {
            cell.sample = n as f64 / total as f64;
            cell.fraction = cell.compose();
        }
        false
    }

    fn apply_event(&mut self, e: &Value) {
        match e["event"].as_str() {
            Some("cell") => {
                let index = e["index"].as_u64().map(|i| i as usize);
                let Some(cell) = index.and_then(|i| self.cells.get_mut(i)) else {
                    return;
                };
                if let Some(state) = e["state"].as_str() {
                    cell.state = state.to_string();
                }
                if let Some(o) = e["output"].as_str() {
                    cell.output = Some(o.to_string());
                }
                if let Some(b) = e["bytes"].as_u64() {
                    cell.bytes = Some(b);
                }
                if let Some(s) = e["sha256"].as_str() {
                    cell.sha256 = Some(s.to_string());
                }
                if let Some(t) = e["elapsed_s"].as_f64() {
                    cell.elapsed_s = Some(t);
                }
                if let Some(files) = e["files"].as_array() {
                    cell.files = files.clone();
                }
                if let Some(p) = e["preview"].as_str() {
                    cell.preview = Some(p.to_string());
                }
                if let Some(err) = e["error"].as_str() {
                    cell.error = Some(err.to_string());
                }
                if let Some(w) = e["warnings"].as_array() {
                    cell.warnings = w
                        .iter()
                        .filter_map(|w| w.as_str().map(String::from))
                        .collect();
                }
                if let (Some(done), Some(total)) =
                    (e["frames_done"].as_u64(), e["frames_total"].as_u64())
                {
                    // The next frame starts over from its first sample.
                    if cell.frames_done != Some(done) {
                        cell.sample = 0.0;
                    }
                    cell.frames_done = Some(done);
                    cell.frames_total = Some(total);
                }
                if cell.finished() {
                    cell.sample = 0.0;
                }
                cell.fraction = cell.compose();
            }
            Some("progress") => {
                if let Some(m) = e["message"].as_str() {
                    self.message = Some(m.to_string());
                }
                // A single cell without frame counts is the whole job.
                let fraction = e["fraction"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
                if let [cell] = self.cells.as_mut_slice()
                    && cell.state == "running"
                    && cell.frames_total.is_none()
                {
                    cell.fraction = cell.fraction.max(fraction);
                }
            }
            Some("done") => self.result = Some(e["data"].clone()),
            Some("error") => self.error = e["message"].as_str().map(String::from),
            _ => {}
        }
    }

    /// Final states once the worker has exited.
    fn finish(&mut self, cancelled: bool, success: bool) {
        if !cancelled && !success && self.error.is_none() {
            // The worker died before reporting (crash, missing bridge, bad file).
            self.error = Some(format!(
                "the render worker exited with code {}; see log_tail",
                self.exit_code
                    .map_or_else(|| "unknown".to_string(), |c| c.to_string())
            ));
        }
        for cell in &mut self.cells {
            if !cell.finished() {
                cell.state = if cancelled { "cancelled" } else { "failed" }.into();
                if !cancelled && cell.error.is_none() {
                    cell.error = self.error.clone();
                }
            }
        }
        let all_ok = self
            .cells
            .iter()
            .all(|c| matches!(c.state.as_str(), "succeeded" | "skipped"));
        self.state = if cancelled {
            JobState::Cancelled
        } else if success && all_ok {
            JobState::Succeeded
        } else {
            JobState::Failed
        };
        if self.cells.len() == 1 {
            let cell = &self.cells[0];
            if let Some(o) = &cell.output {
                self.output = PathBuf::from(o);
            }
            // A failed or cancelled cell may leave an older file at the same path.
            self.size_bytes = matches!(cell.state.as_str(), "succeeded" | "skipped")
                .then(|| {
                    cell.bytes
                        .or_else(|| std::fs::metadata(&self.output).ok().map(|m| m.len()))
                })
                .flatten();
        }
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// `start` admission: enough free space where the outputs go. `extra` is
/// what the job itself needs besides the minimum (its checkpoint). Unknown
/// free space does not stop the job but is said: Ok carries the warning.
pub fn admit(
    free_bytes: Option<u64>,
    min_gb: f64,
    extra: u64,
    path: &str,
) -> Result<Option<String>, String> {
    let Some(free) = free_bytes else {
        return Ok(Some(format!(
            "could not measure the free space at {path}; the {min_gb} GB minimum ({MIN_FREE_ENV}) was not checked"
        )));
    };
    let need = min_gb * 1e9 + extra as f64;
    if (free as f64) < need {
        return Err(format!(
            "Refusing to start: {:.2} GB free on the file system of {path}, below the {min_gb} GB minimum ({MIN_FREE_ENV}){}. Free some space or write the output elsewhere.",
            free as f64 / 1e9,
            if extra > 0 {
                format!(" plus {:.2} GB for the checkpoint", extra as f64 / 1e9)
            } else {
                String::new()
            }
        ));
    }
    Ok(None)
}

/// The minimum free space from a BMCP_MIN_FREE_GB value, and a warning when
/// the value is set but is not a number of GB (the default applies then).
pub fn parse_min_free_gb(value: Option<&str>) -> (f64, Option<String>) {
    let Some(raw) = value else {
        return (DEFAULT_MIN_FREE_GB, None);
    };
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => (v, None),
        _ => (
            DEFAULT_MIN_FREE_GB,
            Some(format!(
                "{MIN_FREE_ENV}='{raw}' is not a number of GB (0 or more); using {DEFAULT_MIN_FREE_GB} GB"
            )),
        ),
    }
}

/// The minimum free space from the environment, and a warning about a
/// value that cannot be used.
pub fn min_free_gb() -> (f64, Option<String>) {
    parse_min_free_gb(std::env::var(MIN_FREE_ENV).ok().as_deref())
}

/// The Python a worker runs: loads this server's own bridge file by path
/// (not a `bmcp_bridge` an add-on or sys.path might offer instead), checks
/// that it is this version, and renders.
fn worker_script(module_dir: &Path, args_lit: &str, preview_lit: &str) -> anyhow::Result<String> {
    let file = module_dir.join(crate::sessions::module_file_name());
    let file_lit = serde_json::to_string(&file.to_string_lossy())?;
    let version_lit = serde_json::to_string(env!("CARGO_PKG_VERSION"))?;
    let module_lit = serde_json::to_string(crate::sessions::BRIDGE_MODULE)?;
    Ok(format!(
        "import sys, importlib.util as u; s = u.spec_from_file_location({module_lit}, {file_lit}); m = u.module_from_spec(s); sys.modules[{module_lit}] = m; s.loader.exec_module(m); assert m.__version__ == {version_lit}, 'the bridge is version ' + m.__version__ + ', not {version}'; m.render_job({args_lit}, {preview_lit})",
        version = env!("CARGO_PKG_VERSION")
    ))
}

/// Deletes the checkpoint of a job that never got as far as a running worker.
struct CheckpointGuard(Option<PathBuf>);

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Removes the (still empty) preview directory of a job that never started.
struct PreviewDirGuard(Option<PathBuf>);

impl Drop for PreviewDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[derive(Default)]
pub struct RenderJobs {
    jobs: Mutex<HashMap<String, JobRecord>>,
    /// Pixel hashes of finished outputs, by file sha256.
    pub pixels: crate::images::PixelCache,
}

impl RenderJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A fresh job id.
    pub fn next_id() -> String {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        format!("render-{}-{seq}", std::process::id())
    }

    /// Starts a worker on `checkpoint`. `args` has its output resolved and
    /// `plan` is what the editing Blender planned (cells and outputs).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        self: &Arc<Self>,
        id: String,
        instance: Option<u32>,
        blender_explicit: Option<&Path>,
        factory_startup: bool,
        checkpoint: PathBuf,
        a: &RenderArgs,
        plan: &Value,
    ) -> anyhow::Result<Value> {
        let checkpoint_guard = CheckpointGuard(Some(checkpoint.clone()));
        // The Blender that wrote the checkpoint renders it, unless one was
        // given: an older one might not read the file.
        let editing = plan["blender"].as_str().map(PathBuf::from);
        let blender = match editing.filter(|p| blender_explicit.is_none() && p.is_file()) {
            Some(path) => path,
            None => find_blender(blender_explicit)?,
        };
        let module_dir = crate::sessions::runtime_bridge_dir()?;
        let output = PathBuf::from(a.output.as_deref().unwrap_or_default());
        let output_dir = plan["output_dir"].as_str().map(String::from);
        let dir = match &output_dir {
            Some(d) => Some(PathBuf::from(d)),
            None => output
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf),
        };
        if let Some(dir) = dir {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let preview_dir = std::env::temp_dir().join(format!("bmcp_{id}_previews"));
        std::fs::create_dir_all(&preview_dir)?;
        let mut preview_guard = PreviewDirGuard(Some(preview_dir.clone()));
        let mut run = a.clone();
        run.action = bmcp_proto::RenderAction::Run;
        run.preview_size = Some(0);
        let args_lit = serde_json::to_string(&serde_json::to_string(&run)?)?;
        let preview_lit = serde_json::to_string(&preview_dir.to_string_lossy().replace('\\', "/"))?;
        let script = worker_script(&module_dir, &args_lit, &preview_lit)?;

        let mut cmd = tokio::process::Command::new(&blender);
        for var in crate::assets::KEY_VARS {
            cmd.env_remove(var);
        }
        cmd.arg("--background");
        if factory_startup {
            cmd.arg("--factory-startup");
        }
        // Blender 4.2+ logs render progress (Sample n/N) only when asked.
        cmd.args(["--log", "render"])
            .arg(&checkpoint)
            .args(["--python-exit-code", "1", "--python-expr"])
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning background render worker {}", blender.display()))?;
        // From here the supervisor task owns the checkpoint: it is deleted when
        // the worker ends, or when the task is dropped with the server.
        preview_guard.0 = None;

        let cells: Vec<Cell> = plan["cells"]
            .as_array()
            .map(|cells| {
                cells
                    .iter()
                    .map(|c| Cell {
                        camera: c["camera"].as_str().unwrap_or("").to_string(),
                        viewpoint: c["viewpoint"].as_str().map(String::from),
                        state: "pending".into(),
                        output: c["output"].as_str().map(String::from),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let rec = JobRecord {
            id: id.clone(),
            instance,
            state: JobState::Running,
            frames: a.frames,
            message: None,
            warnings: plan["warnings"]
                .as_array()
                .map(|w| {
                    w.iter()
                        .filter_map(|w| w.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            output: match (&output_dir, cells.as_slice()) {
                (Some(d), _) => PathBuf::from(d),
                (None, [one]) => one.output.as_deref().map(PathBuf::from).unwrap_or(output),
                _ => output,
            },
            engine: plan["engine"]
                .as_str()
                .map(String::from)
                .or(a.engine.clone()),
            samples: a.samples,
            resolution: a.resolution,
            camera: a.camera.clone(),
            started: Instant::now(),
            elapsed_s: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            cells,
            output_dir,
            error: None,
            result: None,
            cancel_tx: Some(cancel_tx),
        };
        let initial = rec.to_json();
        self.jobs.lock().unwrap().insert(id.clone(), rec);

        let jobs = Arc::clone(self);
        let job_id = id.clone();
        let preview_dir = preview_dir.clone();
        let planned_outputs: Vec<String> = initial["cells"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["output"].as_str().map(String::from))
            .collect();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        tokio::spawn(async move {
            let reader = |stream: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| {
                let jobs = Arc::clone(&jobs);
                let job_id = job_id.clone();
                stream.map(|s| {
                    tokio::spawn(async move {
                        // Byte lines decoded lossily: a log line that is not
                        // UTF-8 must not stop the reading (and the worker).
                        let mut reader = BufReader::new(s);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let line = String::from_utf8_lossy(&buf)
                                .trim_end_matches(['\n', '\r'])
                                .to_string();
                            let mut map = jobs.jobs.lock().unwrap();
                            let Some(job) = map.get_mut(&job_id) else {
                                continue;
                            };
                            if !job.apply_line(&line) {
                                if job.log_tail.len() >= 40 {
                                    job.log_tail.remove(0);
                                }
                                job.log_tail.push(line);
                            }
                        }
                    })
                })
            };
            let t_out = reader(stdout.map(|s| Box::new(s) as _));
            let t_err = reader(stderr.map(|s| Box::new(s) as _));

            let mut cancelled = false;
            let status = tokio::select! {
                _ = &mut cancel_rx => {
                    cancelled = true;
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
                res = child.wait() => res.ok()
            };
            if let Some(h) = t_out {
                let _ = h.await;
            }
            if let Some(h) = t_err {
                let _ = h.await;
            }
            drop(checkpoint_guard);

            let mut map = jobs.jobs.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id) {
                job.elapsed_s = Some(job.started.elapsed().as_secs_f64());
                job.cancel_tx = None;
                job.exit_code = status.and_then(|s| s.code());
                // A cancel that raced the worker's exit still counts.
                let cancelled = cancelled || job.state == JobState::Cancelled;
                job.finish(cancelled, status.is_some_and(|s| s.success()));
                // A killed or failed worker leaves temporary files and
                // previews of cells that did not finish.
                if job.state != JobState::Succeeded {
                    for output in &planned_outputs {
                        files::remove_parts(output);
                    }
                }
                for cell in &mut job.cells {
                    if !matches!(cell.state.as_str(), "succeeded" | "skipped")
                        && let Some(p) = cell.preview.take()
                    {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            drop(map);
            // The previews of EXR/TIFF outputs that finished stay: an empty
            // directory goes.
            let _ = std::fs::remove_dir(&preview_dir);
        });

        Ok(initial)
    }

    /// `instance` is the one the call names: it sees only its own jobs.
    pub fn status(
        &self,
        job_id: Option<&str>,
        instance: Option<u32>,
    ) -> anyhow::Result<(String, Value)> {
        let map = self.jobs.lock().unwrap();
        if let Some(id) = job_id {
            let job = map
                .get(id)
                .with_context(|| format!("unknown render job '{id}'"))?;
            job.owned_by(instance)?;
            let (done, total, fraction) = job.progress();
            let mut text = format!(
                "Job {} | state={} | {done}/{total} cell(s), {:.0}% | elapsed={:.2}s | output={}{}",
                job.id,
                job.state.as_str(),
                fraction * 100.0,
                job.elapsed(),
                job.output.display(),
                job.size_bytes
                    .map(|b| format!(" ({b} bytes)"))
                    .unwrap_or_default()
            );
            if total > 1 || job.cells.iter().any(|c| !c.files.is_empty()) {
                for c in &job.cells {
                    text.push_str(&format!(
                        "\n  {}: {}{}{}",
                        c.camera,
                        c.state,
                        if c.state == "running" {
                            format!(" {:.0}%", c.fraction * 100.0)
                        } else {
                            String::new()
                        },
                        c.output
                            .as_deref()
                            .map(|o| format!(" -> {o}"))
                            .unwrap_or_default()
                    ));
                }
            }
            if let Some(e) = &job.error {
                text.push_str(&format!("\nError: {e}"));
            }
            return Ok((text, job.to_json()));
        }
        let mut list: Vec<&JobRecord> = map
            .values()
            .filter(|j| j.owned_by(instance).is_ok())
            .collect();
        if list.is_empty() {
            return Ok(("No background render jobs.".into(), json!({"jobs": []})));
        }
        list.sort_by_key(|j| j.started);
        let lines: Vec<String> = list
            .iter()
            .map(|j| {
                let (done, total, _) = j.progress();
                format!(
                    "{} | {} | {done}/{total} cell(s) | {:.2}s | {}",
                    j.id,
                    j.state.as_str(),
                    j.elapsed(),
                    j.output.display()
                )
            })
            .collect();
        let arr: Vec<Value> = list.iter().map(|j| j.to_json()).collect();
        Ok((lines.join("\n"), json!({"jobs": arr})))
    }

    pub fn cancel(&self, job_id: &str, instance: Option<u32>) -> anyhow::Result<(String, Value)> {
        let mut map = self.jobs.lock().unwrap();
        let job = map
            .get_mut(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        job.owned_by(instance)?;
        if let Some(tx) = job.cancel_tx.take() {
            let _ = tx.send(());
            job.state = JobState::Cancelled;
            Ok((format!("Cancelled render job {job_id}."), job.to_json()))
        } else {
            Ok((
                format!("Render job {job_id} is already {}.", job.state.as_str()),
                job.to_json(),
            ))
        }
    }

    /// The file action=image shows: a cell's output (or its PNG preview
    /// when the output is EXR/TIFF), or one of its pass PNGs. Returns the
    /// file, the job's status JSON with the choice, and the SHA-256 of the
    /// output file it stands for.
    pub fn output_for_image(
        &self,
        job_id: &str,
        camera: Option<&str>,
        pass: Option<&str>,
        instance: Option<u32>,
    ) -> anyhow::Result<(PathBuf, Value, Option<String>)> {
        let map = self.jobs.lock().unwrap();
        let job = map
            .get(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        job.owned_by(instance)?;
        let mut data = job.to_json();
        if job.cells.is_empty() {
            if job.state != JobState::Succeeded {
                bail!(
                    "render job '{job_id}' is {}: there is no finished image",
                    job.state.as_str()
                );
            }
            if !job.output.is_file() {
                bail!(
                    "render job '{job_id}' output file not found at {}",
                    job.output.display()
                );
            }
            return Ok((job.output.clone(), data, None));
        }
        let names = || {
            job.cells
                .iter()
                .map(|c| c.camera.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let cell = match camera {
            Some(name) => job
                .cells
                .iter()
                .find(|c| c.camera == name)
                .or_else(|| {
                    job.cells
                        .iter()
                        .find(|c| c.camera.eq_ignore_ascii_case(name))
                })
                .with_context(|| {
                    format!(
                        "render job '{job_id}' has no cell '{name}' (cells: {})",
                        names()
                    )
                })?,
            None if job.cells.len() == 1 => &job.cells[0],
            None => bail!(
                "render job '{job_id}' has {} cells: give camera, one of {}",
                job.cells.len(),
                names()
            ),
        };
        if !matches!(cell.state.as_str(), "succeeded" | "skipped") {
            if job.state == JobState::Running {
                bail!(
                    "render job '{job_id}' is still running (cell {} is {})",
                    cell.camera,
                    cell.state
                );
            }
            bail!(
                "cell {} of render job '{job_id}' {}{}",
                cell.camera,
                cell.state,
                cell.error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
        }
        data["cell"] = json!(cell.camera);
        let (path, sha) = match pass {
            Some(p) => {
                let want = p.trim().to_lowercase();
                let found = cell.files.iter().find(|f| {
                    f["kind"] == "pass"
                        && f["pass"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&want))
                        || f["kind"] == "exposure"
                            && f["path"]
                                .as_str()
                                .is_some_and(|n| n.to_lowercase().contains(&format!("_{want}.")))
                });
                let Some(f) = found else {
                    let available: Vec<&str> = cell
                        .files
                        .iter()
                        .filter(|f| f["kind"] == "pass")
                        .filter_map(|f| f["pass"].as_str())
                        .collect();
                    bail!(
                        "cell {} has no PNG of pass '{p}'{}; passes in a multilayer EXR cannot be previewed, render with pass_format=png to see them",
                        cell.camera,
                        if available.is_empty() {
                            String::new()
                        } else {
                            format!(" (available: {})", available.join(", "))
                        }
                    )
                };
                data["pass"] = json!(p);
                (
                    PathBuf::from(f["path"].as_str().unwrap_or_default()),
                    f["sha256"].as_str().map(String::from),
                )
            }
            None => {
                let planned = cell.output.as_deref().unwrap_or_default();
                // An animation's output is a pattern: its first frame is shown.
                let out = if planned.ends_with("####") {
                    files::first_frame_on_disk(planned, job.frames).with_context(|| {
                        format!(
                            "cell {} of render job '{job_id}' has no frame on disk at {planned}",
                            cell.camera
                        )
                    })?
                } else {
                    PathBuf::from(planned)
                };
                let decodable = out.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
                });
                let shown = match (&cell.preview, decodable) {
                    (_, true) => out.clone(),
                    (Some(p), false) => PathBuf::from(p),
                    (None, false) => bail!(
                        "cell {} wrote {}, which has no preview; render to png or jpeg, or open the file directly",
                        cell.camera,
                        out.display()
                    ),
                };
                data["source"] = json!(out.to_string_lossy());
                // The hash of a frame is not the cell's (a pattern has none).
                let sha = if planned.ends_with("####") {
                    None
                } else {
                    cell.sha256.clone()
                };
                (shown, sha)
            }
        };
        if !path.is_file() {
            bail!("render job '{job_id}' file not found at {}", path.display());
        }
        Ok((path, data, sha))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(cells: &[&str]) -> JobRecord {
        JobRecord {
            id: "render-1-1".into(),
            instance: None,
            state: JobState::Running,
            output: PathBuf::from("/tmp/out"),
            engine: Some("CYCLES".into()),
            samples: None,
            resolution: None,
            camera: None,
            started: Instant::now(),
            elapsed_s: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            frames: None,
            message: None,
            warnings: Vec::new(),
            cells: cells
                .iter()
                .map(|c| Cell {
                    camera: c.to_string(),
                    state: "pending".into(),
                    ..Default::default()
                })
                .collect(),
            output_dir: Some("/tmp/out".into()),
            error: None,
            result: None,
            cancel_tx: None,
        }
    }

    #[test]
    fn a_job_answers_only_its_own_instance() {
        let jobs = RenderJobs::default();
        let mut mine = job(&[]);
        mine.instance = Some(7);
        jobs.jobs.lock().unwrap().insert(mine.id.clone(), mine);

        // Unnamed and matching calls see it; another instance does not.
        assert!(jobs.status(Some("render-1-1"), None).is_ok());
        assert!(jobs.status(Some("render-1-1"), Some(7)).is_ok());
        let other = jobs.status(Some("render-1-1"), Some(8)).unwrap_err();
        assert!(
            other.to_string().contains("belongs to instance 7"),
            "{other}"
        );
        assert_eq!(jobs.status(None, Some(8)).unwrap().1, json!({"jobs": []}));
        assert_eq!(
            jobs.status(None, Some(7)).unwrap().1["jobs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(jobs.cancel("render-1-1", Some(8)).is_err());
        let image = jobs
            .output_for_image("render-1-1", None, None, Some(8))
            .unwrap_err();
        assert!(
            image.to_string().contains("belongs to instance 7"),
            "{image}"
        );
    }

    #[test]
    fn worker_lines_drive_cells_and_progress() {
        let mut j = job(&["CamA", "CamB"]);
        assert!(!j.apply_line("00:00.10  render | Fra: 1 | Mem: 0M | Initializing"));
        assert!(j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"camera":"CamA","state":"running"}"#
        ));
        assert!(!j.apply_line(
            "00:00.62  render           | Fra: 1 | Remaining: 00:00.14 | Mem: 3M | Sample 32/128"
        ));
        assert_eq!(j.cells[0].fraction, 0.25);
        assert_eq!(j.progress(), (0, 2, 0.125));
        let status = j.to_json();
        assert_eq!(
            status["running"],
            json!({"camera": "CamA", "fraction": 0.25})
        );
        assert_eq!(
            status["progress"],
            json!({"done": 0, "total": 2, "fraction": 0.125})
        );

        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/tmp/out/CamA.png","bytes":1234,"sha256":"ab","elapsed_s":1.5,"files":[{"kind":"pass","pass":"z","path":"/tmp/out/CamA_z.png"}]}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":1,"state":"skipped","output":"/tmp/out/CamB.png","bytes":99,"sha256":"cd"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":7,"state":"succeeded"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"done","text":"ok","data":{"legend":{"object_index":{"1":"Cube"}}}}"#);
        j.apply_line("BMCP_EVENT not json");
        // An event after unflushed output on the same line still counts.
        let mut k = job(&["X"]);
        assert!(k.apply_line(
            r#"partial log BMCP_EVENT {"event":"cell","index":0,"state":"succeeded"}"#
        ));
        assert_eq!(k.cells[0].state, "succeeded");
        assert_eq!(j.progress(), (2, 2, 1.0));
        j.finish(false, true);
        assert_eq!(j.state, JobState::Succeeded);
        let s = j.to_json();
        assert_eq!(s["cells"][0]["sha256"], "ab");
        assert_eq!(s["cells"][0]["elapsed_s"], 1.5);
        assert_eq!(s["cells"][1]["state"], "skipped");
        assert_eq!(s["legend"]["object_index"]["1"], "Cube");
        assert!(s["running"].is_null());
    }

    #[test]
    fn unfinished_cells_fail_or_cancel_with_the_job() {
        let mut j = job(&["A", "B"]);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/x/A.png"}"#,
        );
        j.apply_line(r#"BMCP_EVENT {"event":"error","message":"RuntimeError: boom"}"#);
        j.finish(false, false);
        assert_eq!(j.state, JobState::Failed);
        assert_eq!(j.cells[1].state, "failed");
        assert_eq!(j.cells[1].error.as_deref(), Some("RuntimeError: boom"));

        let mut c = job(&["A"]);
        c.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        c.finish(true, false);
        assert_eq!(
            (c.state, c.cells[0].state.as_str()),
            (JobState::Cancelled, "cancelled")
        );

        // A worker that exits 0 with a failed cell is a failed job.
        let mut f = job(&["A"]);
        f.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"failed","error":"no camera"}"#,
        );
        f.finish(false, true);
        assert_eq!(f.state, JobState::Failed);

        // A worker that dies without a word still explains itself.
        let mut d = job(&["A"]);
        d.exit_code = Some(255);
        d.finish(false, false);
        assert_eq!(
            d.cells[0].error.as_deref(),
            Some("the render worker exited with code 255; see log_tail")
        );
    }

    #[test]
    fn admission_needs_free_space() {
        assert_eq!(admit(Some(3_000_000_000), 2.0, 0, "/out"), Ok(None));
        let e = admit(Some(1_500_000_000), 2.0, 0, "/out").unwrap_err();
        assert!(
            e.contains("1.50 GB free") && e.contains("BMCP_MIN_FREE_GB") && e.contains("/out"),
            "{e}"
        );
        assert!(admit(Some(9_000_000_000), 10.0, 0, "/data").is_err());
        assert_eq!(admit(Some(0), 0.0, 0, "/x"), Ok(None));
        // The checkpoint is part of what the job needs.
        assert!(admit(Some(2_500_000_000), 2.0, 400_000_000, "/o").is_ok());
        let e = admit(Some(2_300_000_000), 2.0, 400_000_000, "/o").unwrap_err();
        assert!(e.contains("0.40 GB for the checkpoint"), "{e}");
        // Free space that cannot be measured is said, not assumed fine.
        let w = admit(None, 10.0, 0, "/unknown").unwrap().unwrap();
        assert!(w.contains("/unknown") && w.contains("not checked"), "{w}");
    }

    #[test]
    fn an_unusable_minimum_free_space_warns() {
        assert_eq!(parse_min_free_gb(None), (DEFAULT_MIN_FREE_GB, None));
        assert_eq!(parse_min_free_gb(Some(" 0.5 ")), (0.5, None));
        assert_eq!(parse_min_free_gb(Some("0")), (0.0, None));
        for bad in ["two", "-1", "NaN", "inf", ""] {
            let (v, w) = parse_min_free_gb(Some(bad));
            assert_eq!(v, DEFAULT_MIN_FREE_GB, "{bad}");
            let w = w.unwrap_or_else(|| panic!("no warning for '{bad}'"));
            assert!(
                w.contains(MIN_FREE_ENV) && w.contains(&format!("'{bad}'")),
                "{w}"
            );
        }
    }

    #[test]
    fn animation_progress_counts_frames_and_samples() {
        let mut j = job(&["Cam"]);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        // Before the first frame finishes, the samples of frame 1 count.
        j.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.0,"message":"frame 1"}"#);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"running","frames_done":0,"frames_total":4}"#,
        );
        j.apply_line("Fra: 1 | Mem: 3M | Sample 32/64");
        assert_eq!(j.cells[0].fraction, 0.125);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"running","frames_done":2,"frames_total":4}"#,
        );
        assert_eq!(
            j.cells[0].fraction, 0.5,
            "a new frame starts at its first sample"
        );
        j.apply_line("Fra: 3 | Mem: 3M | Sample 16/64");
        assert_eq!(j.cells[0].fraction, 0.5625);
        let s = j.to_json();
        assert_eq!(s["cells"][0]["frames"], json!({"done": 2, "total": 4}));
        assert_eq!(s["progress"]["fraction"], json!(0.563));
        j.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.5,"message":"frame 3 (2/4)"}"#);
        assert_eq!(j.to_json()["progress"]["message"], "frame 3 (2/4)");
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded"}"#);
        assert_eq!(j.progress(), (1, 1, 1.0));

        // A single cell without frame counts follows the progress event.
        let mut k = job(&["Cam"]);
        k.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        k.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.4,"message":"x"}"#);
        assert_eq!(k.cells[0].fraction, 0.4);
        // Several cells: the cells carry the progress, not the event.
        let mut m = job(&["A", "B"]);
        m.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        m.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.5,"message":"x"}"#);
        assert_eq!(m.cells[0].fraction, 0.0);
    }

    #[test]
    fn warnings_of_the_plan_and_the_cells_are_reported() {
        let mut j = job(&["A", "B"]);
        j.warnings = vec!["could not measure the free space".into()];
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":1,"state":"succeeded","warnings":["pass mist is not in the render result"]}"#,
        );
        let s = j.to_json();
        assert_eq!(
            s["warnings"],
            json!([
                "could not measure the free space",
                "B: pass mist is not in the render result"
            ])
        );
        assert_eq!(
            s["cells"][1]["warnings"],
            json!(["pass mist is not in the render result"])
        );
        assert!(s["cells"][0].get("warnings").is_none());
        assert!(job(&["A"]).to_json().get("warnings").is_none());
    }

    #[test]
    fn image_of_an_animation_job_is_its_first_frame() {
        let dir = std::env::temp_dir().join(format!("bmcp_frames_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in [
            "Cam_0003.png",
            "Cam_0002.png",
            "Cam_0002_z.png",
            "Cam_0004.bmcp_part.png",
        ] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let pattern = format!("{}/Cam_####", dir.display());
        let mut j = job(&["Cam"]);
        j.frames = Some([2, 4, 1]);
        j.cells[0].output = Some(pattern.clone());
        j.cells[0].state = "succeeded".into();
        j.state = JobState::Succeeded;
        let jobs = RenderJobs::new();
        jobs.jobs.lock().unwrap().insert(j.id.clone(), j);
        let (path, data, sha) = jobs
            .output_for_image("render-1-1", None, None, None)
            .unwrap();
        assert_eq!(path, dir.join("Cam_0002.png"));
        assert_eq!(data["source"], json!(path.to_string_lossy()));
        assert_eq!(sha, None);
        // A frame outside the rendered range is not the first one.
        jobs.jobs
            .lock()
            .unwrap()
            .get_mut("render-1-1")
            .unwrap()
            .frames = Some([3, 4, 1]);
        let (path, _, _) = jobs
            .output_for_image("render-1-1", None, None, None)
            .unwrap();
        assert_eq!(path, dir.join("Cam_0003.png"));
        std::fs::remove_dir_all(&dir).unwrap();
        let e = jobs
            .output_for_image("render-1-1", None, None, None)
            .unwrap_err();
        assert!(e.to_string().contains("no frame on disk"), "{e}");
    }

    #[test]
    fn the_worker_loads_the_bridge_from_its_exact_path() {
        let script = worker_script(
            Path::new("C:/bridges/0.3.0-1-2"),
            r#""{\"action\":\"run\"}""#,
            r#""/tmp/p""#,
        )
        .unwrap();
        assert!(script.contains("spec_from_file_location"), "{script}");
        assert!(
            script.contains("bridges/0.3.0-1-2") && script.contains("bmcp_bridge"),
            "{script}"
        );
        assert!(!script.contains("sys.path"), "{script}");
        assert!(script.contains(env!("CARGO_PKG_VERSION")), "{script}");
        assert!(
            script.ends_with(r#"m.render_job("{\"action\":\"run\"}", "/tmp/p")"#),
            "{script}"
        );
    }

    #[test]
    fn checkpoint_guard_removes_the_file_unless_disarmed() {
        let dir = std::env::temp_dir().join(format!("bmcp_guard_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (gone, kept) = (dir.join("gone.blend"), dir.join("kept.blend"));
        std::fs::write(&gone, b"x").unwrap();
        std::fs::write(&kept, b"x").unwrap();
        drop(CheckpointGuard(Some(gone.clone())));
        let mut disarmed = CheckpointGuard(Some(kept.clone()));
        disarmed.0 = None;
        drop(disarmed);
        assert!(!gone.exists() && kept.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
