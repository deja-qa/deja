//! Verified app-state checkpoints for shared clean-launch prefixes (`--checkpoints`).
//!
//! A root flow qualifies when it starts from a clean launch and then runs one subflow file
//! (the *prefix*), in either shape:
//!
//! - `launchApp: {clearState: true, clearKeychain: true}` followed by `runFlow: <file>`, or
//! - `runFlow: <file>` whose own first step is that clean launch.
//!
//! The first qualifying run replays the prefix, stops the app, snapshots its persistent state,
//! relaunches it with the same `launchApp` options (without `clearState`), and keeps the
//! snapshot only when the relaunched screen matches the screen the prefix ended on. Later runs
//! restore the snapshot and relaunch instead of replaying the prefix, and continue only when
//! the screen again matches. Every mismatch or failure falls back to an ordinary cold replay,
//! so checkpoints change speed, never pass/fail outcomes.
//!
//! Checkpoints are keyed by the caller's salt (engine version, platform, build fingerprint),
//! the driver's device/runtime scope, the app id, the prefix steps, every file the prefix
//! subflow transitively references, and the run's environment, so any change replays cold.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use deja_core::FlowReferenceKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::driver::UiHierarchy;
use crate::parser::{FlowStep, LaunchAppStep, ParsedFlow, RunFlowStep, RunFlowTarget};

/// Opt-in checkpoint configuration supplied by the composition root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSettings {
    /// Absolute directory holding checkpoint entries (for example `$DEJA_HOME/checkpoints`).
    pub dir: PathBuf,
    /// Caller identity mixed into every key: engine version, platform, and build fingerprint.
    pub salt: String,
    /// How long a relaunch on saved state may take to reach the recorded screen.
    pub verify_wait: Duration,
}

impl CheckpointSettings {
    /// Default wait for a relaunch on saved state to reach the recorded screen.
    pub const DEFAULT_VERIFY_WAIT: Duration = Duration::from_secs(10);

    #[must_use]
    pub fn new(dir: PathBuf, salt: String) -> Self {
        Self {
            dir,
            salt,
            verify_wait: Self::DEFAULT_VERIFY_WAIT,
        }
    }
}

/// How a run used checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckpointStatus {
    /// The prefix was skipped by restoring a verified checkpoint.
    Hit,
    /// The prefix was replayed and a new verified checkpoint was saved.
    Created,
    /// The prefix was replayed cold (no usable checkpoint, or a fallback after a mismatch or failure).
    Replayed,
    /// The flow does not start with a qualifying clean-launch prefix.
    Ineligible,
    /// The driver cannot snapshot and restore app state.
    Unsupported,
}

/// Checkpoint summary attached to [`crate::FlowExecutionOutcome`] when checkpoints are enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointReport {
    pub status: CheckpointStatus,
    /// Short human-readable reason for `replayed`, `ineligible`, and `unsupported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a single execution attempt may do with checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptMode {
    /// Restore when a verified checkpoint exists, otherwise create one.
    Auto,
    /// Never restore; create a checkpoint when none exists.
    CreateOnly,
    /// Plain cold replay.
    Off,
}

/// Why an attempt stopped early so the caller can rerun cold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AttemptAbort {
    /// The restored app did not land on the recorded screen.
    VerifyMismatch,
    /// Checkpoint creation changed app state in a way that differs from a cold run.
    CreateFailed(String),
    /// The flow timeout fired during checkpoint work; replay cold with a fresh timeout.
    OutOfTime,
    /// The screen could not be read to verify; replay cold and keep the checkpoint.
    Inconclusive,
}

/// Per-attempt checkpoint bookkeeping returned with the attempt outcome.
#[derive(Debug, Clone, Default)]
pub(crate) struct AttemptInfo {
    pub key: Option<String>,
    pub status: Option<CheckpointStatus>,
    pub reason: Option<String>,
    pub abort: Option<AttemptAbort>,
    /// `true` once the app was relaunched on restored or snapshotted state.
    pub relaunched: bool,
}

impl AttemptInfo {
    /// `true` when this attempt's later steps ran on restored or relaunched state.
    pub fn used_checkpoint(&self) -> bool {
        self.relaunched
    }

    pub fn set(&mut self, status: CheckpointStatus, reason: Option<String>) {
        self.status = Some(status);
        self.reason = reason;
    }
}

/// Phase of an active checkpoint inside an attempt.
#[derive(Debug, Clone)]
pub(crate) enum ActivePhase {
    /// After the relaunch step, the screen must match `expected`.
    Verify { expected: String },
    /// After the prefix, snapshot, relaunch with `relaunch_steps`, and verify.
    Create { relaunch_steps: Vec<FlowStep> },
}

/// Checkpoint work scheduled to run right after root step `after_root_step`.
#[derive(Debug, Clone)]
pub(crate) struct ActiveCheckpoint {
    pub key: String,
    pub app_id: String,
    pub after_root_step: usize,
    pub phase: ActivePhase,
    /// `true` when the relaunch runs a subflow-owned launch, whose app target must not leak
    /// into the parent flow (a cold file-based subflow restores the parent target on return).
    pub restore_parent_app_id: bool,
}

/// Structural match of a qualifying prefix, before keys and app ids are resolved.
#[derive(Debug, Clone)]
pub(crate) struct PrefixShape<'a> {
    /// Number of root steps the prefix spans (`1` or `2`).
    pub prefix_len: usize,
    /// The clean `launchApp` step.
    pub launch: &'a LaunchAppStep,
    /// The root `runFlow` step and its static file path.
    pub run_flow: &'a RunFlowStep,
    pub file: &'a str,
    /// `true` when the clean launch is the subflow's first step rather than a root step.
    pub launch_in_subflow: bool,
}

fn plain_file_run_flow(step: &FlowStep) -> Option<(&RunFlowStep, &str)> {
    match step {
        FlowStep::RunFlow(rf) if rf.when.is_none() && !rf.optional => match &rf.target {
            RunFlowTarget::File(path) if !path.contains('$') && !path.contains('{') => {
                Some((rf, path.as_str()))
            }
            _ => None,
        },
        _ => None,
    }
}

fn clean_launch(step: &FlowStep) -> Option<&LaunchAppStep> {
    match step {
        // The clean launch must also clear the keychain. Snapshots do not include the
        // simulator-wide keychain, so every relaunch on saved state clears it first; requiring
        // `clearKeychain` means checkpoints only ever do a reset the flow itself performs, and a
        // session left by another run can never stand in for the saved one.
        FlowStep::LaunchApp(launch) if launch.clear_state && launch.clear_keychain => Some(launch),
        _ => None,
    }
}

/// Matches the root-level shape. For the subflow shape, `load_subflow` parses the referenced
/// file; it is only called when the root starts with a plain `runFlow` file step.
pub(crate) fn match_prefix<'a>(
    root: &'a ParsedFlow,
    subflow: Option<&'a ParsedFlow>,
) -> Result<PrefixShape<'a>, &'static str> {
    if !root.header.on_flow_start.is_empty() {
        return Err("the flow has onFlowStart hooks");
    }
    let first = root.steps.first().ok_or("the flow has no steps")?;
    if let Some(launch) = clean_launch(first) {
        let (run_flow, file) = root
            .steps
            .get(1)
            .and_then(plain_file_run_flow)
            .ok_or("the clean launch is not followed by a plain runFlow file step")?;
        return Ok(PrefixShape {
            prefix_len: 2,
            launch,
            run_flow,
            file,
            launch_in_subflow: false,
        });
    }
    let (run_flow, file) = plain_file_run_flow(first)
        .ok_or("the flow does not start with a clean launch or a plain runFlow file step")?;
    let sub = subflow.ok_or("the subflow could not be loaded")?;
    if !sub.header.on_flow_start.is_empty() || !sub.header.on_flow_complete.is_empty() {
        return Err("the subflow has onFlowStart or onFlowComplete hooks");
    }
    let launch = sub
        .steps
        .first()
        .and_then(clean_launch)
        .ok_or("the subflow does not start with launchApp clearState")?;
    Ok(PrefixShape {
        prefix_len: 1,
        launch,
        run_flow,
        file,
        launch_in_subflow: true,
    })
}

/// Steps that relaunch the app on restored state with the prefix's own launch options.
///
/// For the subflow shape, the launch runs in the same scope it has during a cold replay: the
/// root `runFlow.env` frame, then the subflow header `env`, with the subflow header `appId`.
pub(crate) fn relaunch_steps(
    shape: &PrefixShape<'_>,
    subflow: Option<&ParsedFlow>,
) -> Vec<FlowStep> {
    let mut launch = shape.launch.clone();
    // The executor clears the keychain itself right before this relaunch.
    launch.clear_state = false;
    launch.clear_keychain = false;
    if !shape.launch_in_subflow {
        return vec![FlowStep::LaunchApp(launch)];
    }
    let header = subflow.map(|s| &s.header);
    if launch.app_id.is_none() {
        launch.app_id = header.and_then(|h| h.app_id.clone());
    }
    let inner = FlowStep::RunFlow(RunFlowStep {
        target: RunFlowTarget::Commands(vec![FlowStep::LaunchApp(launch)]),
        env: header.map(|h| h.env.clone()).unwrap_or_default(),
        when: None,
        optional: false,
        label: None,
    });
    vec![FlowStep::RunFlow(RunFlowStep {
        target: RunFlowTarget::Commands(vec![inner]),
        env: shape.run_flow.env.clone(),
        when: None,
        optional: false,
        label: None,
    })]
}

/// What a prefix does that a checkpoint hit could not reproduce, collected over the root prefix
/// steps and every flow file the prefix reaches (steps, inline bodies, and header hooks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PrefixAudit {
    /// `launchApp` steps; a hit only reproduces the single clean launch's options.
    pub launches: usize,
    /// Keychain clears, including the clean launch's own; any other one is a reset a hit would
    /// skip.
    pub keychain_clears: usize,
    /// A hit would skip the screenshots and their artifacts.
    pub screenshots: bool,
    /// `addMedia` changes the simulator-wide media library, which snapshots do not include.
    pub adds_media: bool,
}

impl PrefixAudit {
    pub fn add_steps(&mut self, steps: &[FlowStep]) {
        for step in steps {
            match step {
                FlowStep::ClearKeychain => self.keychain_clears += 1,
                FlowStep::LaunchApp(launch) => {
                    self.launches += 1;
                    self.keychain_clears += usize::from(launch.clear_keychain);
                }
                FlowStep::TakeScreenshot(_) => self.screenshots = true,
                FlowStep::AddMedia(_) => self.adds_media = true,
                FlowStep::RunFlow(RunFlowStep {
                    target: RunFlowTarget::Commands(cmds),
                    ..
                }) => self.add_steps(cmds),
                FlowStep::Retry(retry) => {
                    if let RunFlowTarget::Commands(cmds) = &retry.target {
                        self.add_steps(cmds);
                    }
                }
                FlowStep::Repeat(repeat) => self.add_steps(&repeat.commands),
                _ => {}
            }
        }
    }

    pub fn add_flow(&mut self, flow: &ParsedFlow) {
        self.add_steps(&flow.steps);
        self.add_steps(&flow.header.on_flow_start);
        self.add_steps(&flow.header.on_flow_complete);
    }

    /// Why the prefix cannot be checkpointed, if it cannot.
    pub fn ineligible_reason(&self) -> Option<&'static str> {
        if self.keychain_clears > 1 {
            Some("the prefix clears the keychain again after its clean launch")
        } else if self.launches > 1 {
            Some("the prefix launches the app more than once")
        } else if self.screenshots {
            Some("the prefix takes screenshots, which every run must produce")
        } else if self.adds_media {
            Some("the prefix adds media to the simulator, which checkpoints do not save")
        } else {
            None
        }
    }
}

/// Result of waiting for a relaunched screen to match a recorded signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenMatch {
    Matched,
    /// Complete screens were read and none matched.
    Mismatch,
    /// No complete (non-truncated) screen could be read, so nothing is known.
    Inconclusive,
}

/// Inputs that make up a checkpoint key.
pub(crate) struct KeyInputs<'a> {
    pub salt: &'a str,
    pub scope: &'a str,
    pub app_id: &'a str,
    pub prefix_steps: &'a [FlowStep],
    /// Workspace-relative `/` path to sha256 of every file the prefix subflow references.
    pub files: &'a BTreeMap<String, String>,
    pub env: &'a BTreeMap<String, String>,
}

/// Deterministic 64-hex checkpoint key. Environment values are hashed, never stored.
pub(crate) fn checkpoint_key(inputs: &KeyInputs<'_>) -> Result<String, String> {
    let steps = serde_json::to_string(inputs.prefix_steps)
        .map_err(|err| format!("cannot serialize prefix steps: {err}"))?;
    let mut hasher = Sha256::new();
    let mut field = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0u8]);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    };
    field("v", "deja-checkpoint-v1");
    field("salt", inputs.salt);
    field("scope", inputs.scope);
    field("app", inputs.app_id);
    field("steps", &steps);
    for (path, sha) in inputs.files {
        field("file", path);
        field("sha", sha);
    }
    for (k, v) in inputs.env {
        field("envk", k);
        field("envv", v);
    }
    Ok(hex(&hasher.finalize()))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Stable signature of what a screen shows, used to verify that a relaunch on saved state lands
/// where the prefix ended.
///
/// Covers every element with selector-visible text (identifier, label, title, value, or
/// placeholder) and all its ancestors, in tree order, with everything the selector
/// engine can read: type, identifier, label, title, value, placeholder, on-screen, focused,
/// enabled, checked, selected and hittable state, rounded frames, and the direct parent.
/// Subtrees without any such text are ignored, since a dismissed keyboard can leave
/// empty windows behind; anything else that differs replays cold.
pub(crate) fn screen_signature(hierarchy: &UiHierarchy) -> String {
    use std::collections::{HashMap, HashSet};

    let by_index: HashMap<usize, &crate::driver::UiNode> =
        hierarchy.nodes.iter().map(|n| (n.index, n)).collect();
    // Keep every labelled node and all of its ancestors, so direct parent/child relationships
    // (which `childOf`/`containsChild` selectors read) are compared exactly. Only subtrees with
    // no labelled node at all, such as windows a dismissed keyboard leaves behind, are dropped.
    let mut kept: HashSet<usize> = HashSet::new();
    for node in &hierarchy.nodes {
        let has_text = !node.identifier.is_empty()
            || !node.label.is_empty()
            || !node.title.is_empty()
            || node.value.as_deref().is_some_and(|v| !v.is_empty())
            || node
                .placeholder_value
                .as_deref()
                .is_some_and(|v| !v.is_empty());
        if !has_text {
            continue;
        }
        let mut cursor = Some(node.index);
        let mut hops = 0usize;
        while let Some(idx) = cursor {
            if !kept.insert(idx) || hops > hierarchy.nodes.len() {
                break;
            }
            hops += 1;
            cursor = by_index.get(&idx).and_then(|n| n.parent_index);
        }
    }
    let positions: HashMap<usize, u64> = hierarchy
        .nodes
        .iter()
        .filter(|n| kept.contains(&n.index))
        .enumerate()
        .map(|(pos, n)| (n.index, pos as u64))
        .collect();
    let rect = |r: &crate::driver::UiRect| -> [i64; 4] {
        [r.x, r.y, r.width, r.height].map(|v| v.round() as i64)
    };

    let mut hasher = Sha256::new();
    for node in hierarchy.nodes.iter().filter(|n| kept.contains(&n.index)) {
        let value = node.value.as_deref().unwrap_or("");
        let placeholder = node.placeholder_value.as_deref().unwrap_or("");
        for part in [
            node.element_type.as_str(),
            node.identifier.as_str(),
            node.label.as_str(),
            node.title.as_str(),
            value,
            placeholder,
        ] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        hasher.update([
            u8::from(node.value.is_some()),
            u8::from(node.placeholder_value.is_some()),
            u8::from(node.is_on_screen),
            u8::from(node.has_focus),
            u8::from(node.enabled),
            u8::from(node.checked),
            u8::from(node.selected),
            u8::from(node.hittable),
            u8::from(node.visible_frame.is_some()),
        ]);
        let parent = node
            .parent_index
            .and_then(|p| positions.get(&p).copied())
            .unwrap_or(u64::MAX);
        hasher.update(parent.to_le_bytes());
        for v in rect(&node.frame)
            .into_iter()
            .chain(node.visible_frame.as_ref().map(rect).into_iter().flatten())
        {
            hasher.update(v.to_le_bytes());
        }
    }
    hex(&hasher.finalize())
}

/// Walks the prefix subflow's references through an in-memory closure snapshot keyed by
/// workspace-relative `/` paths, returning path -> sha256 for every reachable file.
pub(crate) fn snapshot_subflow_files(
    snapshot: &BTreeMap<String, Vec<u8>>,
    start: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    // Traverse by reference kind (like the closure collector), never by file extension: a
    // `runFlow: setup` without `.yaml` is still a flow whose own references matter.
    let mut queue = vec![(start.to_string(), FlowReferenceKind::Flow)];
    let mut seen = BTreeSet::new();
    while let Some((rel, kind)) = queue.pop() {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let bytes = snapshot
            .get(&rel)
            .ok_or_else(|| format!("{rel} is missing from the closure snapshot"))?;
        out.insert(rel.clone(), sha256_hex(bytes));
        if kind != FlowReferenceKind::Flow {
            continue;
        }
        let text = String::from_utf8_lossy(bytes);
        let refs = deja_core::find_flow_references(&text).map_err(|err| err.to_string())?;
        let parent = Path::new(&rel).parent().unwrap_or(Path::new(""));
        for reference in refs {
            let joined = normalize_rel(&parent.join(&reference.path))
                .ok_or_else(|| format!("reference escapes the workspace: {}", reference.path))?;
            queue.push((joined, reference.kind));
        }
    }
    Ok(out)
}

/// Lexically normalizes a workspace-relative path, rejecting escapes above the root.
fn normalize_rel(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Stored checkpoint metadata (`manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    pub version: u32,
    pub status: ManifestStatus,
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ManifestStatus {
    /// `state/` holds a verified snapshot.
    Ready,
    /// This key cannot be checkpointed (relaunch lands elsewhere, or snapshot failed); replay cold.
    Unverifiable,
}

const MANIFEST_VERSION: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";
/// Subdirectory of an entry holding the driver's snapshot.
pub(crate) const STATE_DIR: &str = "state";

/// Filesystem store of checkpoint entries: `<dir>/<key>/{manifest.json,state/}`.
#[derive(Debug, Clone)]
pub(crate) struct CheckpointStore {
    dir: PathBuf,
}

/// Lookup result for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    Missing,
    Ready {
        screen_hash: String,
        state_dir: PathBuf,
    },
    Unverifiable,
}

impl CheckpointStore {
    /// Opens (creating when needed) the absolute store directory, refusing symlinks.
    pub fn open(dir: &Path) -> Result<Self, String> {
        if !dir.is_absolute() {
            return Err("checkpoint directory must be absolute".to_string());
        }
        create_private_dir_all(dir)
            .map_err(|err| format!("cannot create checkpoint dir: {err}"))?;
        let meta = fs::symlink_metadata(dir)
            .map_err(|err| format!("cannot stat checkpoint dir: {err}"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("checkpoint dir is not a real directory".to_string());
        }
        // Snapshots hold real app data (sessions, databases), so only the owner may read them.
        ensure_owner_only(dir, &meta)?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    fn entry(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }

    pub fn lookup(&self, key: &str) -> Lookup {
        let entry = self.entry(key);
        let Ok(meta) = fs::symlink_metadata(&entry) else {
            return Lookup::Missing;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Lookup::Missing;
        }
        let manifest = fs::read(entry.join(MANIFEST_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok());
        match manifest {
            Some(m) if m.version == MANIFEST_VERSION => match (m.status, m.screen_hash) {
                (ManifestStatus::Ready, Some(screen_hash)) => {
                    let state_dir = entry.join(STATE_DIR);
                    if state_dir.is_dir() {
                        Lookup::Ready {
                            screen_hash,
                            state_dir,
                        }
                    } else {
                        Lookup::Missing
                    }
                }
                (ManifestStatus::Unverifiable, _) => Lookup::Unverifiable,
                _ => Lookup::Missing,
            },
            _ => Lookup::Missing,
        }
    }

    /// Fresh private staging directory for a new entry (not yet visible to lookups).
    pub fn staging(&self, key: &str) -> Result<PathBuf, String> {
        let path = self.dir.join(format!(".tmp-{key}-{}", unique_suffix()));
        private_dir_builder()
            .create(&path)
            .map_err(|err| format!("cannot create staging dir: {err}"))?;
        Ok(path)
    }

    /// Writes the manifest into `staging` and publishes it atomically as the entry for `key`.
    /// When another run published the same key first, the staging copy is discarded.
    pub fn commit(&self, key: &str, staging: &Path, manifest: &Manifest) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|err| format!("cannot encode manifest: {err}"))?;
        fs::write(staging.join(MANIFEST_FILE), bytes)
            .map_err(|err| format!("cannot write manifest: {err}"))?;
        if fs::rename(staging, self.entry(key)).is_ok() {
            return Ok(());
        }
        // Another run published first: keep its entry when it is usable. An unusable entry
        // (corrupt manifest, missing state) is replaced instead of blocking every later run.
        if self.lookup(key) != Lookup::Missing {
            let _ = fs::remove_dir_all(staging);
            return Ok(());
        }
        self.invalidate(key);
        fs::rename(staging, self.entry(key)).map_err(|err| {
            let _ = fs::remove_dir_all(staging);
            format!("cannot publish checkpoint: {err}")
        })
    }

    /// Records that `key` cannot be checkpointed, so later runs replay cold without retrying.
    pub fn mark_unverifiable(&self, key: &str, app_id: &str, reason: &str) {
        let Ok(staging) = self.staging(key) else {
            return;
        };
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            status: ManifestStatus::Unverifiable,
            app_id: app_id.to_string(),
            screen_hash: None,
            reason: Some(reason.to_string()),
            created_at_ms: now_ms(),
        };
        let _ = self.commit(key, &staging, &manifest);
    }

    /// Removes the entry for `key` (atomically hidden first, then deleted).
    pub fn invalidate(&self, key: &str) {
        let entry = self.entry(key);
        if fs::symlink_metadata(&entry).is_err() {
            return;
        }
        let trash = self.dir.join(format!(".trash-{key}-{}", unique_suffix()));
        if fs::rename(&entry, &trash).is_ok() {
            let _ = fs::remove_dir_all(&trash);
        }
    }

    pub fn discard(staging: &Path) {
        let _ = fs::remove_dir_all(staging);
    }
}

fn private_dir_builder() -> fs::DirBuilder {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
}

fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = private_dir_builder();
    builder.recursive(true);
    builder.create(dir)
}

/// Requires the store to be owned by this user and closed to everyone else, tightening a
/// store this user owns and refusing one owned by someone else.
#[cfg(unix)]
fn ensure_owner_only(dir: &Path, meta: &fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // A file this process creates is owned by this user; compare that with the store's owner.
    let probe = dir.join(format!(".owner-probe-{}", unique_suffix()));
    let own_uid = fs::File::create(&probe)
        .and_then(|file| file.metadata())
        .map(|m| m.uid());
    let _ = fs::remove_file(&probe);
    let own_uid = own_uid.map_err(|err| format!("cannot probe checkpoint dir owner: {err}"))?;
    if meta.uid() != own_uid {
        return Err("checkpoint dir is owned by another user".to_string());
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("cannot restrict checkpoint dir permissions: {err}"))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_owner_only(_dir: &Path, _meta: &fs::Metadata) -> Result<(), String> {
    Ok(())
}

pub(crate) fn ready_manifest(app_id: &str, screen_hash: &str) -> Manifest {
    Manifest {
        version: MANIFEST_VERSION,
        status: ManifestStatus::Ready,
        app_id: app_id.to_string(),
        screen_hash: Some(screen_hash.to_string()),
        reason: None,
        created_at_ms: now_ms(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_flow;

    fn parse(yaml: &str) -> ParsedFlow {
        parse_flow(yaml).expect("parse")
    }

    #[test]
    fn root_clean_launch_then_run_flow_matches() {
        let root = parse(
            "appId: a.b\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n- runFlow: login.yaml\n- tapOn: Go\n",
        );
        let shape = match_prefix(&root, None).expect("match");
        assert_eq!(shape.prefix_len, 2);
        assert_eq!(shape.file, "login.yaml");
        assert!(!shape.launch_in_subflow);
        let relaunch = relaunch_steps(&shape, None);
        match &relaunch[..] {
            [FlowStep::LaunchApp(l)] => assert!(!l.clear_state),
            other => panic!("unexpected relaunch steps: {other:?}"),
        }
    }

    #[test]
    fn subflow_owning_clean_launch_matches_and_keeps_scope() {
        let root = parse(
            "appId: a.b\n---\n- runFlow:\n    file: login.yaml\n    env:\n      USER: me\n- tapOn: Go\n",
        );
        let sub = parse(
            "appId: c.d\nenv:\n  PASS: x\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n    arguments:\n      flag: on\n- tapOn: Sign in\n",
        );
        let shape = match_prefix(&root, Some(&sub)).expect("match");
        assert_eq!(shape.prefix_len, 1);
        assert!(shape.launch_in_subflow);
        let relaunch = relaunch_steps(&shape, Some(&sub));
        let FlowStep::RunFlow(outer) = &relaunch[0] else {
            panic!("outer runFlow expected");
        };
        assert_eq!(outer.env.get("USER").map(String::as_str), Some("me"));
        let RunFlowTarget::Commands(cmds) = &outer.target else {
            panic!("commands expected");
        };
        let FlowStep::RunFlow(inner) = &cmds[0] else {
            panic!("inner runFlow expected");
        };
        assert_eq!(inner.env.get("PASS").map(String::as_str), Some("x"));
        let RunFlowTarget::Commands(inner_cmds) = &inner.target else {
            panic!("inner commands expected");
        };
        let FlowStep::LaunchApp(l) = &inner_cmds[0] else {
            panic!("launch expected");
        };
        assert!(!l.clear_state);
        assert_eq!(l.app_id.as_deref(), Some("c.d"));
        assert_eq!(l.arguments.len(), 1);
    }

    #[test]
    fn non_qualifying_shapes_are_rejected() {
        for yaml in [
            "appId: a\n---\n- launchApp\n- runFlow: login.yaml\n",
            "appId: a\n---\n- launchApp:\n    clearState: true\n- tapOn: X\n",
            "appId: a\n---\n- launchApp:\n    clearState: true\n- runFlow: l.yaml\n",
            "appId: a\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n- runFlow:\n    file: l.yaml\n    optional: true\n",
            "appId: a\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n- runFlow:\n    file: l.yaml\n    when:\n      visible: X\n",
            "appId: a\nonFlowStart:\n  - tapOn: X\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n- runFlow: l.yaml\n",
        ] {
            assert!(
                match_prefix(&parse(yaml), None).is_err(),
                "should reject: {yaml}"
            );
        }
        let root = parse("appId: a\n---\n- runFlow: l.yaml\n");
        let sub = parse("appId: a\n---\n- tapOn: X\n");
        assert!(match_prefix(&root, Some(&sub)).is_err());
    }

    #[test]
    fn prefix_audit_finds_keychain_extra_launches_and_screenshots_anywhere() {
        let audit = |yaml: &str| {
            let mut a = PrefixAudit::default();
            a.add_flow(&parse(yaml));
            a
        };
        let clean = audit(
            "appId: a\n---\n- launchApp:\n    clearState: true\n    clearKeychain: true\n- tapOn: X\n",
        );
        assert_eq!(clean.ineligible_reason(), None);
        for yaml in [
            "appId: a\n---\n- clearKeychain\n",
            "appId: a\n---\n- tapOn: X\n- launchApp:\n    clearKeychain: true\n",
            "appId: a\n---\n- runFlow:\n    commands:\n      - clearKeychain\n",
            "appId: a\n---\n- repeat:\n    times: 2\n    commands:\n      - clearKeychain\n",
            "appId: a\nonFlowComplete:\n  - clearKeychain\n---\n- tapOn: X\n",
        ] {
            assert!(audit(yaml).keychain_clears >= 1, "should detect: {yaml}");
        }
        let relaunching = audit(
            "appId: a\n---\n- launchApp:\n    clearState: true\n- runFlow:\n    commands:\n      - launchApp:\n          arguments:\n            mode: b\n",
        );
        assert_eq!(relaunching.launches, 2);
        assert!(relaunching.ineligible_reason().is_some());
        let shooting = audit("appId: a\nonFlowStart:\n  - takeScreenshot: s\n---\n- tapOn: X\n");
        assert!(shooting.screenshots);
        assert!(shooting.ineligible_reason().is_some());
        let media = audit("appId: a\n---\n- addMedia:\n    - a.png\n");
        assert!(media.adds_media);
        assert!(media.ineligible_reason().is_some());
    }

    #[test]
    fn key_changes_with_every_input() {
        let steps = parse("appId: a\n---\n- runFlow: l.yaml\n").steps;
        let other_steps = parse("appId: a\n---\n- runFlow: m.yaml\n").steps;
        let files: BTreeMap<String, String> = [("l.yaml".to_string(), "aa".to_string())].into();
        let other_files: BTreeMap<String, String> =
            [("l.yaml".to_string(), "bb".to_string())].into();
        let env: BTreeMap<String, String> = [("K".to_string(), "v".to_string())].into();
        let other_env: BTreeMap<String, String> = [("K".to_string(), "w".to_string())].into();
        let base = KeyInputs {
            salt: "s",
            scope: "ios:u:r",
            app_id: "a",
            prefix_steps: &steps,
            files: &files,
            env: &env,
        };
        let k = checkpoint_key(&base).expect("key");
        assert_eq!(k.len(), 64);
        assert_eq!(k, checkpoint_key(&base).expect("key"));
        let variants = [
            KeyInputs { salt: "t", ..base },
            KeyInputs {
                scope: "ios:v:r",
                ..base
            },
            KeyInputs {
                app_id: "b",
                ..base
            },
            KeyInputs {
                prefix_steps: &other_steps,
                ..base
            },
            KeyInputs {
                files: &other_files,
                ..base
            },
            KeyInputs {
                env: &other_env,
                ..base
            },
        ];
        for v in &variants {
            assert_ne!(checkpoint_key(v).expect("key"), k);
        }
    }

    #[test]
    fn snapshot_walk_follows_nested_references() {
        let mut snap = BTreeMap::new();
        snap.insert(
            "flows/login.yaml".to_string(),
            b"appId: a\n---\n- runFlow: common/otp.yaml\n- addMedia:\n    - ../media/a.png\n"
                .to_vec(),
        );
        snap.insert(
            "flows/common/otp.yaml".to_string(),
            b"appId: a\n---\n- tapOn: OK\n".to_vec(),
        );
        snap.insert("media/a.png".to_string(), b"png".to_vec());
        snap.insert("flows/unrelated.yaml".to_string(), b"x".to_vec());
        let files = snapshot_subflow_files(&snap, "flows/login.yaml").expect("walk");
        let keys: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["flows/common/otp.yaml", "flows/login.yaml", "media/a.png"]
        );

        // A flow referenced without a YAML extension is still traversed.
        let mut snap = BTreeMap::new();
        snap.insert(
            "login.yaml".to_string(),
            b"appId: a\n---\n- runFlow: setup\n".to_vec(),
        );
        snap.insert(
            "setup".to_string(),
            b"appId: a\n---\n- runFlow: nested.yaml\n".to_vec(),
        );
        snap.insert(
            "nested.yaml".to_string(),
            b"appId: a\n---\n- tapOn: X\n".to_vec(),
        );
        let files = snapshot_subflow_files(&snap, "login.yaml").expect("walk");
        assert!(files.contains_key("nested.yaml"), "{files:?}");
    }

    #[test]
    fn screen_signature_ignores_empty_containers_and_geometry() {
        use crate::driver::{UiNode, UiRect};
        let node = |ty: &str, id: &str, label: &str| UiNode {
            element_type: ty.to_string(),
            identifier: id.to_string(),
            label: label.to_string(),
            ..UiNode::default()
        };
        let base = vec![
            node("Application", "", "Shop"),
            node("Other", "", ""),
            node("StaticText", "screen_catalog", "Catalog"),
            node("Button", "add_to_cart", "Add to cart"),
        ];
        // Tree: Application(0) > Other(1) > {Catalog(2), Add to cart(3)}.
        let mut base = base;
        for (i, n) in base.iter_mut().enumerate() {
            n.index = i;
            n.parent_index = match i {
                0 => None,
                1 => Some(0),
                _ => Some(1),
            };
        }
        let sig = |nodes: Vec<UiNode>| {
            screen_signature(&UiHierarchy {
                nodes,
                ..UiHierarchy::default()
            })
        };
        let reference = sig(base.clone());

        // A dismissed keyboard leaves empty windows behind after a relaunch.
        let mut relaunched = base.clone();
        let mut window = node("Window", "", "");
        window.index = 4;
        let mut other = node("Other", "", "");
        other.index = 5;
        other.parent_index = Some(4);
        relaunched.push(window);
        relaunched.push(other);
        assert_eq!(sig(relaunched), reference);

        // Moving an element, re-parenting it, or changing hittability changes the signature.
        let mut moved = base.clone();
        moved[2].frame = UiRect::new(1.0, 2.0, 3.0, 4.0);
        assert_ne!(sig(moved), reference);
        let mut reparented = base.clone();
        reparented[3].parent_index = Some(2);
        assert_ne!(sig(reparented), reference);

        // An unlabelled field is still compared through its placeholder.
        let mut field = node("TextField", "", "");
        field.index = 7;
        field.parent_index = Some(1);
        field.placeholder_value = Some("Email".to_string());
        let mut with_field = base.clone();
        with_field.push(field.clone());
        let with_placeholder = sig(with_field.clone());
        with_field[4].placeholder_value = None;
        assert_ne!(sig(with_field), with_placeholder);

        // Inserting an unlabelled wrapper between a labelled node and its parent changes the
        // direct-child structure, so it changes the signature.
        let mut wrapped = base.clone();
        let mut wrapper = node("Other", "", "");
        wrapper.index = 9;
        wrapper.parent_index = Some(1);
        wrapped[3].parent_index = Some(9);
        wrapped.insert(3, wrapper);
        assert_ne!(sig(wrapped), reference);
        let mut toggled_hit = base.clone();
        toggled_hit[3].hittable = !toggled_hit[3].hittable;
        assert_ne!(sig(toggled_hit), reference);

        // A different screen, label, or element type changes the signature.
        let mut other = base.clone();
        other[2].label = "Login".to_string();
        assert_ne!(sig(other), reference);
        let mut retyped = base.clone();
        retyped[3].element_type = "StaticText".to_string();
        assert_ne!(sig(retyped), reference);

        // Control state that selectors and assertions can read changes it too.
        let mut toggled = base.clone();
        toggled[3].checked = true;
        assert_ne!(sig(toggled), reference);
        let mut disabled = base.clone();
        disabled[3].enabled = false;
        assert_ne!(sig(disabled), reference);
        let mut typed = base.clone();
        typed[2].value = Some("qa@example.com".to_string());
        assert_ne!(sig(typed), reference);
        let mut focused = base.clone();
        focused[3].has_focus = true;
        assert_ne!(sig(focused), reference);
        let mut scrolled_away = base;
        scrolled_away[3].is_on_screen = false;
        assert_ne!(sig(scrolled_away), reference);
    }

    #[test]
    fn store_commit_lookup_invalidate_round_trip() {
        let tmp = std::env::temp_dir().join(format!("deja-ckpt-test-{}", unique_suffix()));
        let store = CheckpointStore::open(&tmp).expect("open");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).expect("stat").permissions().mode() & 0o777;
            assert_eq!(mode(&tmp), 0o700, "the store must be owner-only");
            let staging = store.staging("perm").expect("staging");
            assert_eq!(mode(&staging), 0o700, "staging must be owner-only");
            CheckpointStore::discard(&staging);
            // An existing store with loose permissions is tightened on open.
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).expect("loosen");
            CheckpointStore::open(&tmp).expect("reopen");
            assert_eq!(mode(&tmp), 0o700);
        }
        assert_eq!(store.lookup("k1"), Lookup::Missing);
        let staging = store.staging("k1").expect("staging");
        fs::create_dir(staging.join(STATE_DIR)).expect("state");
        store
            .commit("k1", &staging, &ready_manifest("a", "h1"))
            .expect("commit");
        match store.lookup("k1") {
            Lookup::Ready { screen_hash, .. } => assert_eq!(screen_hash, "h1"),
            other => panic!("expected ready, got {other:?}"),
        }
        // A second publisher for the same key loses quietly and leaves no staging behind.
        let staging2 = store.staging("k1").expect("staging2");
        fs::create_dir(staging2.join(STATE_DIR)).expect("state2");
        store
            .commit("k1", &staging2, &ready_manifest("a", "h2"))
            .expect("commit2");
        assert!(!staging2.exists());
        store.invalidate("k1");
        assert_eq!(store.lookup("k1"), Lookup::Missing);

        // A corrupt entry is replaced by the next publisher instead of blocking it.
        fs::create_dir_all(tmp.join("k3").join("junk")).expect("corrupt entry");
        let staging3 = store.staging("k3").expect("staging3");
        fs::create_dir(staging3.join(STATE_DIR)).expect("state3");
        store
            .commit("k3", &staging3, &ready_manifest("a", "h3"))
            .expect("commit over corrupt entry");
        assert!(matches!(store.lookup("k3"), Lookup::Ready { .. }));
        store.invalidate("k3");
        store.mark_unverifiable("k2", "a", "relaunch differs");
        assert_eq!(store.lookup("k2"), Lookup::Unverifiable);
        let leftovers: Vec<_> = fs::read_dir(&tmp)
            .expect("read")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
        let _ = fs::remove_dir_all(&tmp);
    }
}
