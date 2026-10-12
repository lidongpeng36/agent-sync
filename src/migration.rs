//! Explicit official-format migration, separate from synchronization/merging.
use crate::adapters::codex;
use crate::core::{Inventory, ResourceSelection, inventory};
use crate::remote::{Request, create_backup};
use crate::state::{self, TransactionJournal, TransactionPhase};
use crate::transport::SshTransport;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct EndpointPlan {
    pub root: String,
    pub inventory: Inventory,
    pub sessions: BTreeMap<String, (String, String)>,
    pub eligible: Vec<String>,
    pub threads: Vec<String>,
}

pub struct Plan {
    local: EndpointPlan,
    remote: EndpointPlan,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.local.eligible.is_empty() && self.remote.eligible.is_empty()
    }

    pub fn print(&self, host: &str) {
        for (side, plan) in [("local", &self.local), (host, &self.remote)] {
            println!(
                "migration: {side}, CODEX_HOME={}, {} legacy sessions",
                plan.root,
                plan.eligible.len()
            );
            for id in &plan.eligible {
                println!("  {id}: legacy -> paginated");
            }
        }
        println!("Official Codex migration only; memory content choices remain part of sync.");
        if self.is_empty() {
            println!("status: already migrated; no files changed");
        } else {
            println!(
                "next: finish Codex writers on both roots, then rerun this migrate command with --apply; agent-sync backs up both endpoints first"
            );
        }
    }
}

pub fn parse_thread(value: &str) -> Result<String, String> {
    uuid::Uuid::parse_str(value)
        .map(|id| id.to_string())
        .map_err(|_| "thread must be a UUID".to_owned())
}

#[derive(Deserialize)]
struct OfficialReport {
    outcomes: Vec<Outcome>,
}

#[derive(Deserialize)]
struct Outcome {
    thread_id: String,
    rollout_path: String,
    status: String,
}

fn official(root: &Path, threads: &[String], apply: bool) -> Result<OfficialReport> {
    for id in threads {
        parse_thread(id).map_err(anyhow::Error::msg)?;
    }
    let mut stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let mut command = Command::new("codex");
    command
        .args(["migrate-rollouts", "--json"])
        .env("CODEX_HOME", root)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    for id in threads {
        command.arg("--thread").arg(id);
    }
    if apply {
        command.arg("--apply");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("cannot start codex migrate-rollouts; install/update Codex on this endpoint")?;
    let start = Instant::now();
    let status = loop {
        if start.elapsed() > Duration::from_secs(1800)
            || stdout.metadata()?.len() > 16 * 1024 * 1024
            || stderr.metadata()?.len() > 16 * 1024 * 1024
        {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "Codex migration timed out or exceeded output limits; inspect migration backups/journal before retrying"
            );
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if !status.success() {
        bail!(
            "codex migrate-rollouts failed ({status}); check `codex migrate-rollouts --help` and update Codex if unavailable; private subprocess output withheld"
        );
    }
    use std::io::{Seek, SeekFrom};
    stdout.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    stdout.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .context("unsupported official migration report; update Codex/agent-sync")
}

// Databases never cross SSH: they are only inventoried and backed up in place.
fn excluded(path: &Path) -> bool {
    if !codex::archive_excluded(path, ResourceSelection::All) {
        return false;
    }
    let name = path.to_string_lossy();
    path.components().count() != 1 || !is_database(&name)
}

fn is_database(name: &str) -> bool {
    let name = name
        .strip_suffix("-wal")
        .or_else(|| name.strip_suffix("-shm"))
        .unwrap_or(name);
    name.ends_with(".sqlite")
        && name.rsplit_once('_').is_some_and(|(_, suffix)| {
            suffix
                .strip_suffix(".sqlite")
                .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        })
}

pub fn inspect(root: &Path, threads: &[String]) -> Result<EndpointPlan> {
    let root = root
        .canonicalize()
        .context("Codex migration root must exist")?;
    let before = inventory(&root, excluded)?;
    let sessions = codex::migration_sessions(&root)?;
    let report = official(&root, threads, false)?;
    let mut eligible = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for outcome in report.outcomes {
        let (path, format) = sessions
            .get(&outcome.thread_id)
            .context("official migration reported an unknown session")?;
        if !threads.is_empty() && !threads.contains(&outcome.thread_id) {
            bail!("official migration returned an unselected session");
        }
        if !seen.insert(outcome.thread_id.clone())
            || Path::new(&outcome.rollout_path) != root.join(path)
        {
            bail!("official migration returned a duplicate or unexpected rollout path");
        }
        match (outcome.status.as_str(), format.as_str()) {
            ("eligible", "legacy") => {
                eligible.insert(outcome.thread_id);
            }
            ("already_paginated", "paginated") => {}
            _ => bail!(
                "Codex migration blocked for {}: status={}; inspect this thread with official codex migrate-rollouts on {}",
                outcome.thread_id,
                outcome.status,
                root.display()
            ),
        }
    }
    let expected: BTreeSet<_> = sessions
        .keys()
        .filter(|id| threads.is_empty() || threads.contains(id))
        .cloned()
        .collect();
    if seen != expected {
        bail!("official migration omitted sessions; refusing an incomplete plan");
    }
    if inventory(&root, excluded)?.generation != before.generation {
        bail!("Codex data changed during migration inspection; finish writers and retry");
    }
    Ok(EndpointPlan {
        root: root.to_string_lossy().into_owned(),
        inventory: before,
        sessions,
        eligible: eligible.into_iter().collect(),
        threads: threads.to_vec(),
    })
}

pub fn prepare(
    local: &Path,
    remote: &str,
    transport: &SshTransport,
    threads: &[String],
    state_root: &Path,
) -> Result<Plan> {
    let local_journal = state::load_transaction(state_root, "codex")?;
    let remote_journal: Option<TransactionJournal> =
        transport.remote_request(&Request::GetTransaction {
            agent: "codex".into(),
        })?;
    for journal in local_journal.iter().chain(remote_journal.iter()) {
        if journal.phase != TransactionPhase::Verified {
            bail!(
                "unfinished codex sync transaction ({:?}); recovery required before migration. Backups: local={}, remote={}",
                journal.operation,
                journal.local_backup,
                journal.remote_backup
            );
        }
    }
    let local = inspect(local, threads).context("inspect local migration")?;
    let remote: EndpointPlan = transport
        .remote_request(&Request::CodexMigrationInspect {
            root: remote.to_owned(),
            threads: threads.to_vec(),
        })
        .context("inspect remote migration")?;
    for id in threads {
        if !local.sessions.contains_key(id) && !remote.sessions.contains_key(id) {
            bail!("selected thread {id} does not exist on either endpoint");
        }
    }
    Ok(Plan { local, remote })
}

pub fn ensure_quiet(root: &Path) -> Result<()> {
    if !codex::local_active_writer_ids(root)?.is_empty() {
        bail!(
            "active Codex writers block migration; finish sessions on {}",
            root.display()
        );
    }
    let output = Command::new("lsof")
        .args(["-F0pafn", "+D"])
        .arg(root)
        .output()
        .context("migration requires lsof to inspect root writers")?;
    if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.is_empty() {
        bail!("cannot inspect migration writers; lsof failed");
    }
    for field in output.stdout.split(|b| *b == 0) {
        let field = std::str::from_utf8(field)?.trim_start_matches('\n');
        if field == "aw"
            || field == "au"
            || field
                .strip_prefix('f')
                .is_some_and(|fd| fd.ends_with('w') || fd.ends_with('u'))
        {
            bail!(
                "open write descriptors block migration; finish Codex and other writers on {}",
                root.display()
            );
        }
    }
    Ok(())
}

pub fn revalidate(plan: &EndpointPlan) -> Result<()> {
    let root = Path::new(&plan.root);
    ensure_quiet(root)?;
    if inspect(root, &plan.threads)? != *plan {
        bail!("migration plan is stale; rerun migrate without --apply");
    }
    Ok(())
}

pub fn backup(plan: &EndpointPlan, stamp: &str) -> Result<String> {
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        bail!("invalid migration backup stamp");
    }
    revalidate(plan)?;
    let root = Path::new(&plan.root);
    if std::fs::symlink_metadata(root.join("sync-backups"))
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        bail!("migration backup directory must not be a symlink");
    }
    let path = root
        .join("sync-backups")
        .join(format!("migration-before-{stamp}.tar.gz"));
    if path.exists() {
        bail!("migration backup already exists");
    }
    create_backup(
        root,
        &path,
        &plan
            .inventory
            .entries
            .iter()
            .map(|e| e.path.clone())
            .collect::<Vec<_>>(),
    )?;
    File::open(path.parent().context("backup parent")?)?.sync_all()?;
    revalidate(plan)?;
    Ok(path.to_string_lossy().into_owned())
}

pub fn execute(plan: &EndpointPlan) -> Result<Inventory> {
    revalidate(plan)?;
    if !plan.eligible.is_empty() {
        let report = official(Path::new(&plan.root), &plan.eligible, true)?;
        let mut migrated = BTreeSet::new();
        for outcome in report.outcomes {
            if outcome.status != "migrated"
                || !plan.eligible.contains(&outcome.thread_id)
                || !migrated.insert(outcome.thread_id.clone())
            {
                bail!(
                    "official migration did not complete the approved plan; retain backups and journal"
                );
            }
            let expected = Path::new(&plan.root).join(&plan.sessions[&outcome.thread_id].0);
            if Path::new(&outcome.rollout_path) != expected {
                bail!("migration returned unexpected path");
            }
        }
        if migrated.len() != plan.eligible.len() {
            bail!("official migration omitted approved sessions");
        }
    }
    verify(plan)
}

pub fn verify(plan: &EndpointPlan) -> Result<Inventory> {
    let root = Path::new(&plan.root);
    ensure_quiet(root)?;
    let sessions = codex::migration_sessions(root)?;
    let mut expected = plan.sessions.clone();
    for id in &plan.eligible {
        expected.get_mut(id).context("unknown eligible session")?.1 = "paginated".into();
    }
    if sessions != expected {
        bail!("migration verification failed: session identities, paths or formats differ");
    }
    let result = inventory(root, excluded)?;
    let changed_paths: BTreeSet<_> = plan
        .eligible
        .iter()
        .map(|id| plan.sessions[id].0.as_str())
        .collect();
    let stable = |inv: &Inventory| {
        inv.entries
            .iter()
            .filter(|e| !is_database(&e.path) && !changed_paths.contains(e.path.as_str()))
            .map(|e| (e.path.clone(), e.sha256.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    if stable(&result) != stable(&plan.inventory) {
        bail!("migration changed unselected content; retain backups and journal");
    }
    Ok(result)
}

pub fn apply(plan: Plan, transport: &SshTransport, state_root: &Path) -> Result<()> {
    let local_id = state::node_id(state_root)?;
    let remote_id = transport.remote_node_id()?;
    let _guards = transport.sync_guards(
        state_root,
        &local_id,
        &remote_id,
        "codex",
        ResourceSelection::All,
    )?;
    transport.ensure_no_pending_transaction(state_root, "codex")?;
    if plan.is_empty() {
        return Ok(());
    }
    revalidate(&plan.local)?;
    let _: serde_json::Value = transport.remote_request(&Request::CodexMigrationCheck {
        plan: plan.remote.clone(),
    })?;
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%6f").to_string();
    let local_backup = backup(&plan.local, &stamp)?;
    println!("migration backup: local={local_backup}");
    let remote_backup: String = transport.remote_request(&Request::CodexMigrationBackup {
        plan: plan.remote.clone(),
        stamp,
    })?;
    println!(
        "migration backup: remote={}:{remote_backup}",
        transport.host
    );
    // Both backups and both durable journals precede the first official write.
    // Migration has two independent results, never a shared sync manifest.
    let mut journal = TransactionJournal::new(
        "codex",
        ResourceSelection::All,
        &local_id,
        &remote_id,
        &plan.local.inventory.generation,
        &plan.remote.inventory.generation,
        &plan.local.inventory.generation,
        Path::new(&local_backup),
        &remote_backup,
    );
    journal.operation = state::TransactionOperation::CodexMigration;
    transport.save_transaction_pair(state_root, &journal)?;
    let result = (|| -> Result<()> {
        let local_result = execute(&plan.local)?;
        journal.phase = TransactionPhase::LocalApplied;
        transport.save_transaction_pair(state_root, &journal)?;
        let remote_result: Inventory = transport.remote_request(&Request::CodexMigrationApply {
            plan: plan.remote.clone(),
        })?;
        journal.phase = TransactionPhase::RemoteApplied;
        transport.save_transaction_pair(state_root, &journal)?;
        if verify(&plan.local)? != local_result {
            bail!("local migration changed before final verification");
        }
        let remote_verified: Inventory =
            transport.remote_request(&Request::CodexMigrationVerify {
                plan: plan.remote.clone(),
            })?;
        if remote_verified != remote_result {
            bail!("remote migration changed before final verification");
        }
        use sha2::{Digest, Sha256};
        journal.result_content_hash = hex::encode(Sha256::digest(format!(
            "{}:{}",
            state::content_hash(&local_result),
            state::content_hash(&remote_result)
        )));
        journal.phase = TransactionPhase::Verified;
        transport.save_transaction_pair(state_root, &journal)?;
        transport.clear_transaction_pair(state_root, &journal)?;
        Ok(())
    })();
    result.with_context(|| format!("migration interrupted; recovery required, do not retry over the journal. Backups: local={local_backup}, remote={}:{remote_backup}", transport.host))
}
