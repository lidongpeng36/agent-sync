use crate::core::{Inventory, ResourceSelection, file_lock_is_held, inventory_cached};
use crate::state::{Checkpoint, TransactionJournal};
use anyhow::{Context, Result, bail};
use filetime::FileTime;
use fs2::FileExt;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use walkdir::WalkDir;

pub const PROTOCOL_VERSION: u32 = 9;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupKind {
    Codex,
    Claude,
    Opencode,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct BackupPruneResult {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub retained_sets: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    NodeId,
    Doctor {
        root: String,
        agent: String,
    },
    Inventory {
        root: String,
        agent: String,
        resources: ResourceSelection,
        #[serde(default)]
        excluded_ids: Vec<String>,
        #[serde(default)]
        excluded_projects: Vec<String>,
        peer_id: String,
    },
    MemoryBaseline {
        agent: String,
        root: String,
        peer: crate::memory_merge::Endpoint,
        resources: ResourceSelection,
    },
    SaveMemoryBaseline {
        agent: String,
        root: String,
        baseline: crate::memory_merge::Baseline,
    },
    SaveCheckpoint {
        checkpoint: Checkpoint,
    },
    GetTransaction {
        agent: String,
    },
    PutTransaction {
        journal: TransactionJournal,
    },
    ClearTransaction {
        agent: String,
        transaction_id: String,
    },
    HoldSyncLock {
        agent: String,
        resources: ResourceSelection,
    },
    ClaudeMtimes {
        root: String,
        include_memory: bool,
    },
    ClaudeActivity {
        root: String,
        session_ids: Vec<String>,
    },
    ClaudeWriters {
        root: String,
    },
    SetMtimes {
        root: String,
        items: Vec<MtimeUpdate>,
    },
    CodexActiveWriters {
        root: String,
    },
    OpenCodeInventory {
        root: String,
        resources: ResourceSelection,
        peer_id: String,
        #[serde(default)]
        previous: Option<Inventory>,
    },
    OpenCodeExports {
        ids: Vec<String>,
    },
    OpenCodeWriters {
        root: String,
    },
    OpenCodeBackup {
        root: String,
        stamp: String,
    },
    HoldCoordinationLock {
        root: String,
    },
    Backup {
        root: String,
        backup_dir: String,
        stamp: String,
        members: Vec<String>,
    },
    PruneBackups {
        root: String,
        agent: BackupKind,
        keep: usize,
        protected_stamp: String,
    },
    CodexState {
        root: String,
        stamp: String,
        times: Option<BTreeMap<String, StateTimes>>,
    },
    CodexRuntime,
    CodexMigrationInspect {
        root: String,
        threads: Vec<String>,
    },
    CodexMigrationCheck {
        plan: crate::migration::EndpointPlan,
    },
    CodexMigrationBackup {
        plan: crate::migration::EndpointPlan,
        stamp: String,
    },
    CodexMigrationApply {
        plan: crate::migration::EndpointPlan,
    },
    CodexMigrationVerify {
        plan: crate::migration::EndpointPlan,
    },
    CodexCatalog {
        root: String,
        ids: Vec<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MtimeUpdate {
    pub path: String,
    pub sha256: String,
    pub mtime_ns: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateTimes {
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub recency_at_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub protocol: u32,
    pub ok: bool,
    #[serde(default)]
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    fn success<T: Serialize>(value: T) -> Result<Self> {
        Ok(Self {
            protocol: PROTOCOL_VERSION,
            ok: true,
            value: serde_json::to_value(value)?,
            error: None,
        })
    }

    fn failure(error: anyhow::Error) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            ok: false,
            value: Value::Null,
            error: Some(format!("{error:#}")),
        }
    }
}

pub fn serve(protocol: u32) -> Result<()> {
    if protocol != PROTOCOL_VERSION {
        bail!("unsupported protocol {protocol}; expected {PROTOCOL_VERSION}");
    }
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = String::new();
    input.read_line(&mut line)?;
    if line.is_empty() {
        bail!("missing remote request");
    }
    let request: Request = serde_json::from_str(&line).context("decode remote request")?;
    let hold = matches!(
        request,
        Request::HoldCoordinationLock { .. } | Request::HoldSyncLock { .. }
    );
    let result = dispatch(request);
    let response = match result {
        Ok(value) => Response::success(value)?,
        Err(error) => Response::failure(error),
    };
    serde_json::to_writer(io::stdout().lock(), &response)?;
    println!();
    io::stdout().flush()?;
    if hold && response.ok {
        let mut sink = Vec::new();
        input.read_to_end(&mut sink)?;
    }
    Ok(())
}

fn dispatch(request: Request) -> Result<Value> {
    match request {
        Request::Ping => Ok(serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "executable_sha256": executable_sha256()?,
        })),
        Request::NodeId => Ok(serde_json::json!({
            "node_id": crate::state::node_id(&crate::state::default_state_root()?)?,
        })),
        Request::Doctor { root, agent } => {
            let root = expand_root(&root)?;
            if !root.is_dir() {
                bail!("remote {agent} root does not exist: {}", root.display());
            }
            match agent.as_str() {
                "claude" if Command::new("lsof").arg("-v").output().is_err() => {
                    bail!("remote lsof command is missing")
                }
                "opencode" if Command::new("opencode").arg("--version").output().is_err() => {
                    bail!("remote opencode command is missing")
                }
                "opencode" if Command::new("lsof").arg("-v").output().is_err() => {
                    bail!("remote lsof command is missing")
                }
                "opencode" => {
                    let output = Command::new("opencode").args(["db", "path"]).output()?;
                    if !output.status.success() {
                        bail!("remote `opencode db path` failed");
                    }
                    let reported = PathBuf::from(String::from_utf8(output.stdout)?.trim());
                    let configured = fs::canonicalize(root.join("opencode.db"))?;
                    let reported = fs::canonicalize(reported)?;
                    if reported != configured {
                        bail!(
                            "remote OpenCode root differs from `opencode db path`: configured={}, reported={}",
                            configured.display(),
                            reported.display()
                        );
                    }
                }
                "codex" | "claude" => {}
                _ => bail!("unknown agent: {agent}"),
            }
            Ok(serde_json::json!({ "ready": true }))
        }
        Request::Inventory {
            root,
            agent,
            resources,
            excluded_ids,
            excluded_projects,
            peer_id,
        } => {
            let root = expand_root(&root)?;
            let activity = crate::adapters::claude_activity::Activity {
                sessions: excluded_ids.iter().cloned().collect(),
                projects: excluded_projects.into_iter().collect(),
            };
            activity.validate()?;
            let state_root = crate::state::default_state_root()?;
            let previous = crate::state::load(&state_root, &agent, &peer_id, resources)?;
            let (value, _) = inventory_cached(
                &root,
                |path| {
                    inventory_excluded(&agent, resources, path)
                        || (agent == "claude" && activity.excludes(path))
                        || (agent != "claude"
                            && excluded_ids
                                .iter()
                                .any(|id| path.to_string_lossy().contains(id))
                            || (!excluded_ids.is_empty()
                                && matches!(
                                    path.to_string_lossy().as_ref(),
                                    "history.jsonl" | "session_index.jsonl"
                                )))
                },
                previous.as_ref().map(|value| &value.inventory),
            )?;
            Ok(serde_json::to_value(value)?)
        }
        Request::MemoryBaseline {
            agent,
            root,
            peer,
            resources,
        } => {
            let endpoint = crate::memory_merge::Endpoint::new(
                crate::state::node_id(&crate::state::default_state_root()?)?,
                &expand_root(&root)?,
            )?;
            let scope = crate::memory_merge::Scope::new(endpoint, peer, resources)?;
            let baseline =
                crate::memory_merge::load(&crate::memory_merge::storage_root_for(&agent)?, &scope)?
                    .filter(|b| b.agent == agent);
            Ok(serde_json::to_value(crate::memory_merge::View {
                scope,
                baseline,
            })?)
        }
        Request::SaveMemoryBaseline {
            agent,
            root,
            baseline,
        } => {
            baseline.validate()?;
            if baseline.agent != agent {
                bail!("baseline agent mismatch");
            }
            let root = fs::canonicalize(expand_root(&root)?)?;
            let endpoint = crate::memory_merge::Endpoint::new(
                crate::state::node_id(&crate::state::default_state_root()?)?,
                &root,
            )?;
            if !baseline.scope.endpoints.contains(&endpoint) {
                bail!("memory baseline remote root/node mismatch");
            }
            let journal =
                crate::state::load_transaction(&crate::state::default_state_root()?, &agent)?
                    .context("memory baseline requires a verified transaction")?;
            // Independently read back all eligible files; do not accept coordinator text blindly.
            let mut actual = crate::memory_merge::Baseline::capture_agent(
                &agent,
                baseline.scope.clone(),
                baseline.transaction_id.clone(),
                &root,
                &baseline.excluded_ids,
                &baseline.excluded_projects,
            )?;
            actual.set_review_policy(baseline.review_policy.clone())?;
            if actual != baseline {
                bail!("remote memory baseline content differs from verified result");
            }
            crate::memory_merge::save_verified(
                &crate::memory_merge::storage_root_for(&agent)?,
                &baseline,
                &journal,
            )?;
            Ok(serde_json::json!({ "saved": true }))
        }
        Request::SaveCheckpoint { checkpoint } => {
            crate::state::save(&crate::state::default_state_root()?, &checkpoint)?;
            Ok(serde_json::json!({ "saved": true }))
        }
        Request::GetTransaction { agent } => Ok(serde_json::to_value(
            crate::state::load_transaction(&crate::state::default_state_root()?, &agent)?,
        )?),
        Request::PutTransaction { journal } => {
            crate::state::save_transaction(&crate::state::default_state_root()?, &journal)?;
            Ok(serde_json::json!({ "saved": true }))
        }
        Request::ClearTransaction {
            agent,
            transaction_id,
        } => {
            crate::state::clear_transaction(
                &crate::state::default_state_root()?,
                &agent,
                &transaction_id,
            )?;
            Ok(serde_json::json!({ "cleared": true }))
        }
        Request::HoldSyncLock { agent, resources } => {
            let guard = crate::state::acquire_sync_lock(
                &crate::state::default_state_root()?,
                &agent,
                resources,
            )?;
            std::mem::forget(guard);
            Ok(serde_json::json!({ "locked": true }))
        }
        Request::ClaudeMtimes {
            root,
            include_memory,
        } => Ok(serde_json::to_value(claude_mtimes(
            &expand_root(&root)?,
            include_memory,
        )?)?),
        Request::ClaudeActivity { root, session_ids } => {
            let root = expand_root(&root)?;
            let mut activity = crate::adapters::claude_activity::detect(&root)?;
            activity.sessions.extend(session_ids);
            activity.validate()?;
            crate::adapters::claude_activity::map_projects(&root, &mut activity)?;
            Ok(serde_json::to_value(activity)?)
        }
        Request::ClaudeWriters { root } => Ok(serde_json::json!({
            "active": claude_writers(&expand_root(&root)?)?,
        })),
        Request::SetMtimes { root, items } => {
            set_mtimes(&expand_root(&root)?, &items)?;
            Ok(serde_json::json!({ "updated": items.len() }))
        }
        Request::CodexActiveWriters { root } => Ok(serde_json::to_value(codex_active_writers(
            &expand_root(&root)?,
        )?)?),
        Request::OpenCodeInventory {
            root,
            resources,
            peer_id,
            previous,
        } => {
            let state_root = crate::state::default_state_root()?;
            let checkpoint = crate::state::load(&state_root, "opencode", &peer_id, resources)?;
            Ok(serde_json::to_value(opencode_inventory(
                &expand_root(&root)?,
                previous
                    .as_ref()
                    .or_else(|| checkpoint.as_ref().map(|value| &value.inventory)),
            )?)?)
        }
        Request::OpenCodeExports { ids } => Ok(serde_json::to_value(opencode_exports(&ids)?)?),
        Request::OpenCodeWriters { root } => Ok(serde_json::json!({
            "active": sqlite_writers(&expand_root(&root)?.join("opencode.db"))?,
        })),
        Request::OpenCodeBackup { root, stamp } => Ok(serde_json::json!({
            "path": opencode_backup(&expand_root(&root)?, &stamp)?,
        })),
        Request::HoldCoordinationLock { root } => {
            let root = expand_root(&root)?;
            let path = root.join("thread-writer-locks/.coordination.lock");
            if let Some(parent) = path.parent() {
                private_dir(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?;
            file.lock_exclusive()?;
            // Keep the descriptor alive until serve() observes EOF.
            std::mem::forget(file);
            Ok(serde_json::json!({ "locked": true }))
        }
        Request::Backup {
            root,
            backup_dir,
            stamp,
            members,
        } => {
            let root = expand_root(&root)?;
            let out = root
                .join(checked_relative(&backup_dir)?)
                .join(format!("before-{stamp}.tar.gz"));
            create_backup(&root, &out, &members)?;
            Ok(serde_json::json!({ "path": out.to_string_lossy() }))
        }
        Request::PruneBackups {
            root,
            agent,
            keep,
            protected_stamp,
        } => Ok(serde_json::to_value(prune_backups(
            &expand_root(&root)?,
            agent,
            keep,
            &protected_stamp,
        )?)?),
        Request::CodexState { root, stamp, times } => {
            let root = expand_root(&root)?;
            if let Some(times) = times {
                Ok(serde_json::json!({ "changed": repair_state(&root, &times)? }))
            } else {
                Ok(serde_json::json!({
                    "path": backup_state(&root, &stamp)?.to_string_lossy()
                }))
            }
        }
        Request::CodexRuntime => {
            let output = Command::new("codex")
                .arg("--version")
                .output()
                .context("remote Codex session apply requires codex for catalog repair")?;
            if !output.status.success() {
                bail!("remote codex runtime check failed");
            }
            Ok(serde_json::json!({"ready":true}))
        }
        Request::CodexMigrationInspect { root, threads } => Ok(serde_json::to_value(
            crate::migration::inspect(&expand_root(&root)?, &threads)?,
        )?),
        Request::CodexMigrationCheck { plan } => {
            crate::migration::revalidate(&plan)?;
            Ok(serde_json::json!({"ready":true}))
        }
        Request::CodexMigrationBackup { plan, stamp } => Ok(serde_json::to_value(
            crate::migration::backup(&plan, &stamp)?,
        )?),
        Request::CodexMigrationApply { plan } => {
            let journal =
                crate::state::load_transaction(&crate::state::default_state_root()?, "codex")?
                    .context("migration requires a prepared transaction and backup")?;
            if journal.operation != crate::state::TransactionOperation::CodexMigration
                || journal.phase != crate::state::TransactionPhase::LocalApplied
                || journal.remote_generation != plan.inventory.generation
                || Path::new(&journal.remote_backup).parent()
                    != Some(Path::new(&plan.root).join("sync-backups").as_path())
                || !Path::new(&journal.remote_backup).is_file()
            {
                bail!("migration transaction/backup does not match the approved plan");
            }
            Ok(serde_json::to_value(crate::migration::execute(&plan)?)?)
        }
        Request::CodexMigrationVerify { plan } => {
            Ok(serde_json::to_value(crate::migration::verify(&plan)?)?)
        }
        Request::CodexCatalog { root, ids } => {
            let root = expand_root(&root)?;
            Ok(serde_json::json!(
                crate::adapters::codex::reconcile_catalog(&root, &ids)?
            ))
        }
    }
}

fn inventory_excluded(agent: &str, resources: ResourceSelection, path: &Path) -> bool {
    let first = path.components().next().map(|part| part.as_os_str());
    match agent {
        "codex" => {
            let memory = first == Some("memories".as_ref());
            let sessions = matches!(
                first,
                Some(value)
                    if value == "sessions"
                        || value == "archived_sessions"
                        || value == "history.jsonl"
                        || value == "session_index.jsonl"
            );
            let private_memory = memory
                && path
                    .components()
                    .skip(1)
                    .any(|part| part.as_os_str() == ".git" || part.as_os_str() == ".omx");
            (!resources.memory() && memory)
                || (!resources.sessions() && sessions)
                || (!memory && !sessions)
                || private_memory
                || path.to_string_lossy().contains("sync-backups")
        }
        "claude" => {
            let parts = path.components().collect::<Vec<_>>();
            if first != Some("projects".as_ref()) {
                return true;
            }
            let memory = parts.get(2).map(|part| part.as_os_str()) == Some("memory".as_ref());
            let managed_memory = memory
                && parts.len() == 4
                && Path::new(parts[3].as_os_str())
                    .extension()
                    .and_then(|extension| extension.to_str())
                    == Some("md");
            if memory && !managed_memory {
                return true;
            }
            (!resources.memory() && memory)
                || (!resources.sessions() && !memory)
                || path.to_string_lossy().contains("sync-backups")
        }
        _ => true,
    }
}

fn expand_root(root: &str) -> Result<PathBuf> {
    if root == "~" {
        return dirs::home_dir().context("remote home directory is unavailable");
    }
    if let Some(rest) = root.strip_prefix("~/") {
        return Ok(dirs::home_dir()
            .context("remote home directory is unavailable")?
            .join(rest));
    }
    Ok(PathBuf::from(root))
}

fn checked_relative(value: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("unsafe relative path: {value}");
    }
    Ok(path)
}

fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(hex::encode(digest.finalize()))
}

fn executable_sha256() -> Result<String> {
    sha256(&std::env::current_exe()?)
}

fn claude_mtimes(root: &Path, include_memory: bool) -> Result<BTreeMap<String, i64>> {
    let base = root.join("projects");
    let mut result = BTreeMap::new();
    if !base.exists() {
        return Ok(result);
    }
    for entry in WalkDir::new(&base).follow_links(false).sort_by_file_name() {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry.path().strip_prefix(&base)?;
        let is_memory = relative
            .components()
            .nth(1)
            .is_some_and(|v| v.as_os_str() == "memory");
        if is_memory && !include_memory {
            continue;
        }
        let ns = entry
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?;
        result.insert(
            Path::new("projects")
                .join(relative)
                .to_string_lossy()
                .into_owned(),
            i64::try_from(ns.as_nanos()).context("mtime exceeds i64")?,
        );
    }
    Ok(result)
}

fn claude_writers(root: &Path) -> Result<bool> {
    crate::adapters::claude::local_has_writers(root)
}

pub(crate) fn set_mtimes(root: &Path, items: &[MtimeUpdate]) -> Result<()> {
    for item in items {
        let relative = checked_relative(&item.path)?;
        let path = root.join(relative);
        if sha256(&path)? != item.sha256 {
            bail!("content changed before mtime normalization: {}", item.path);
        }
        filetime::set_file_mtime(
            path,
            FileTime::from_unix_time(
                item.mtime_ns / 1_000_000_000,
                (item.mtime_ns % 1_000_000_000) as u32,
            ),
        )?;
    }
    Ok(())
}

fn codex_active_writers(root: &Path) -> Result<Vec<String>> {
    let directory = root.join("thread-writer-locks");
    let mut active = Vec::new();
    if !directory.exists() {
        return Ok(active);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name
            .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
            .find(|part| uuid::Uuid::parse_str(part).is_ok())
        else {
            continue;
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())?;
        if file_lock_is_held(&file)? {
            active.push(id.to_owned());
        }
    }
    active.sort();
    Ok(active)
}

fn valid_opencode_session_id(id: &str) -> bool {
    id.starts_with("ses_")
        && id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

fn opencode_exports(ids: &[String]) -> Result<BTreeMap<String, Value>> {
    let mut exports = BTreeMap::new();
    for id in ids {
        if !valid_opencode_session_id(id) {
            bail!("unsafe OpenCode session id: {id:?}");
        }
        let output_file = tempfile::NamedTempFile::new()?;
        let output = Command::new("opencode")
            .args(["export", id])
            .stdout(Stdio::from(output_file.reopen()?))
            .output()?;
        if !output.status.success() {
            bail!(
                "remote OpenCode export failed for {id}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let value: Value = serde_json::from_slice(&fs::read(output_file.path())?)
            .with_context(|| format!("decode remote OpenCode session {id}"))?;
        if value.pointer("/info/id").and_then(Value::as_str) != Some(id) {
            bail!("remote OpenCode export id mismatch for {id}");
        }
        exports.insert(id.clone(), value);
    }
    Ok(exports)
}

fn opencode_inventory(root: &Path, previous: Option<&Inventory>) -> Result<Inventory> {
    crate::adapters::opencode::cached_inventory(root, previous)
}

fn sqlite_writers(database: &Path) -> Result<bool> {
    let output = Command::new("lsof")
        .args(["-Fpf"])
        .arg(database)
        .output()
        .context("run lsof for OpenCode database")?;
    let mut current = false;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if line.starts_with('p') {
            current = true;
        } else if current
            && line.starts_with('f')
            && line[1..].chars().take_while(char::is_ascii_digit).count() > 0
            && line
                .chars()
                .any(|character| character == 'w' || character == 'u')
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn opencode_backup(root: &Path, stamp: &str) -> Result<String> {
    let directory = root.join("agent-sync-backups");
    private_dir(&directory)?;
    let destination = directory.join(format!("before-{stamp}.db"));
    let connection = Connection::open(root.join("opencode.db"))?;
    connection.execute(
        "VACUUM INTO ?1",
        params![destination.to_string_lossy().as_ref()],
    )?;
    Ok(destination.to_string_lossy().into_owned())
}

pub fn create_backup(root: &Path, out: &Path, members: &[String]) -> Result<()> {
    if let Some(parent) = out.parent() {
        private_dir(parent)?;
    }
    let partial = PathBuf::from(format!("{}.partial", out.display()));
    let result = (|| -> Result<()> {
        let file = File::create(&partial)?;
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        archive.follow_symlinks(false);
        for member in members {
            let relative = checked_relative(member)?;
            let path = root.join(&relative);
            if path.is_dir() {
                archive.append_dir_all(&relative, &path)?;
            } else if path.exists() {
                archive.append_path_with_name(&path, &relative)?;
            }
        }
        let encoder = archive.into_inner()?;
        let file = encoder.finish()?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&partial, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&partial, out)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

pub fn prune_backups(
    root: &Path,
    agent: BackupKind,
    keep: usize,
    protected_stamp: &str,
) -> Result<BackupPruneResult> {
    if keep == 0 {
        bail!("backup retention must be at least 1");
    }
    if !valid_backup_stamp(protected_stamp) {
        bail!("invalid protected backup stamp");
    }
    let (directory, suffix) = match agent {
        BackupKind::Codex => (root.join("sync-backups"), ".tar.gz"),
        BackupKind::Claude => (root.join("agent-sync-backups"), ".tar.gz"),
        BackupKind::Opencode => (root.join("agent-sync-backups"), ".db"),
    };
    let mut sets = Vec::new();
    for entry in fs::read_dir(&directory)
        .with_context(|| format!("read backup directory {}", directory.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(stamp) = name
            .strip_prefix("before-")
            .and_then(|value| value.strip_suffix(suffix))
            .filter(|value| valid_backup_stamp(value))
        else {
            continue;
        };
        sets.push((stamp.to_owned(), entry.path()));
    }
    sets.sort_by(|left, right| left.0.cmp(&right.0));
    if !sets.iter().any(|(stamp, _)| stamp == protected_stamp) {
        bail!("protected backup set is missing");
    }

    let retained = sets
        .iter()
        .rev()
        .filter(|(stamp, _)| stamp != protected_stamp)
        .take(keep.saturating_sub(1))
        .map(|(stamp, _)| stamp.clone())
        .chain(std::iter::once(protected_stamp.to_owned()))
        .collect::<std::collections::BTreeSet<_>>();
    let mut result = BackupPruneResult {
        removed_files: 0,
        removed_bytes: 0,
        retained_sets: retained.len(),
    };
    for (stamp, path) in sets {
        if retained.contains(&stamp) {
            continue;
        }
        result.removed_bytes += fs::metadata(&path)?.len();
        fs::remove_file(&path).with_context(|| format!("remove old backup {}", path.display()))?;
        result.removed_files += 1;
        if matches!(agent, BackupKind::Codex) {
            let companion = directory.join(format!("state-before-{stamp}.sqlite"));
            match fs::symlink_metadata(&companion) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    result.removed_bytes += metadata.len();
                    fs::remove_file(&companion)
                        .with_context(|| format!("remove old backup {}", companion.display()))?;
                    result.removed_files += 1;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(result)
}

fn valid_backup_stamp(value: &str) -> bool {
    let parts = value.split('-').collect::<Vec<_>>();
    matches!(parts.as_slice(), [date, time] | [date, time, _] if date.len() == 8 && time.len() == 6)
        && parts.iter().enumerate().all(|(index, part)| {
            (index < 2 || part.len() == 6) && part.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn state_db(root: &Path) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(number) = name
            .strip_prefix("state_")
            .and_then(|v| v.strip_suffix(".sqlite"))
            .and_then(|v| v.parse::<u64>().ok())
        {
            candidates.push((number, entry.path()));
        }
    }
    candidates.sort_by_key(|value| value.0);
    candidates.pop().map(|value| value.1).context("no state db")
}

fn backup_state(root: &Path, stamp: &str) -> Result<PathBuf> {
    let source = Connection::open(state_db(root)?)?;
    let directory = root.join("sync-backups");
    private_dir(&directory)?;
    let out = directory.join(format!("state-before-{stamp}.sqlite"));
    source.backup("main", &out, None)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&out, fs::Permissions::from_mode(0o600))?;
    }
    Ok(out)
}

fn repair_state(root: &Path, times: &BTreeMap<String, StateTimes>) -> Result<usize> {
    let mut connection = Connection::open(state_db(root)?)?;
    let transaction = connection.transaction()?;
    let mut changed = 0;
    for (id, value) in times {
        changed += transaction.execute(
            "UPDATE threads SET created_at=?1,created_at_ms=?2,updated_at=?3,updated_at_ms=?4,recency_at=?5,recency_at_ms=?6 WHERE id=?7 AND (created_at_ms!=?2 OR updated_at_ms!=?4 OR recency_at_ms!=?6)",
            params![
                value.created_at_ms / 1000,
                value.created_at_ms,
                value.updated_at_ms / 1000,
                value.updated_at_ms,
                value.recency_at_ms / 1000,
                value.recency_at_ms,
                id
            ],
        )?;
    }
    transaction.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_relative_paths() {
        assert!(checked_relative("projects/a.jsonl").is_ok());
        assert!(checked_relative("../outside").is_err());
        assert!(checked_relative("/absolute").is_err());
    }

    #[test]
    fn backup_contains_nested_directory_files() -> Result<()> {
        let source = tempfile::tempdir()?;
        private_dir(&source.path().join("projects/example"))?;
        fs::write(
            source.path().join("projects/example/session.jsonl"),
            b"event\n",
        )?;
        let output = source.path().join("backups/before-test.tar.gz");
        create_backup(source.path(), &output, &["projects".to_owned()])?;

        let unpacked = tempfile::tempdir()?;
        let decoder = flate2::read::GzDecoder::new(File::open(output)?);
        let mut archive = tar::Archive::new(decoder);
        archive.unpack(unpacked.path())?;
        assert_eq!(
            fs::read(unpacked.path().join("projects/example/session.jsonl"))?,
            b"event\n"
        );
        Ok(())
    }

    #[test]
    fn backup_pruning_keeps_protected_set_and_unknown_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join("sync-backups");
        private_dir(&directory)?;
        for stamp in ["20260810-010101-000001", "20260811-010101-000001"] {
            fs::write(directory.join(format!("before-{stamp}.tar.gz")), stamp)?;
            fs::write(
                directory.join(format!("state-before-{stamp}.sqlite")),
                stamp,
            )?;
        }
        fs::write(
            directory.join("state-before-catalog-time-repair.sqlite"),
            b"manual",
        )?;
        fs::write(directory.join("before-manual.tar.gz"), b"manual")?;

        let result = prune_backups(root.path(), BackupKind::Codex, 1, "20260810-010101-000001")?;
        assert_eq!(result.removed_files, 2);
        assert_eq!(result.retained_sets, 1);
        assert!(
            directory
                .join("before-20260810-010101-000001.tar.gz")
                .is_file()
        );
        assert!(
            directory
                .join("state-before-20260810-010101-000001.sqlite")
                .is_file()
        );
        assert!(
            directory
                .join("state-before-catalog-time-repair.sqlite")
                .is_file()
        );
        assert!(directory.join("before-manual.tar.gz").is_file());
        Ok(())
    }
}
