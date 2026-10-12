#![cfg(unix)]
use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const ID: &str = "019fe9a3-6ea4-71e1-bfce-ddfc8243ef05";
const SECOND: &str = "019fe9a3-6ea4-71e1-bfce-ddfc8243ef06";

struct Fixture {
    _temp: tempfile::TempDir,
    local_home: PathBuf,
    remote_home: PathBuf,
    local: PathBuf,
    remote: PathBuf,
    path: std::ffi::OsString,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let local_home = temp.path().join("local-home");
        let remote_home = temp.path().join("remote-home");
        let local = local_home.join("custom codex's root");
        let remote = remote_home.join("custom codex's root");
        for root in [&local, &remote] {
            fs::create_dir_all(root.join("sessions/2026/08/11")).unwrap();
            fs::create_dir_all(root.join("memories")).unwrap();
            fs::write(root.join("memories/MEMORY.md"), "keep memory\n").unwrap();
            for id in [ID, SECOND] {
                let record = serde_json::json!({"type":"session_meta","payload":{"id":id,"timestamp":"2026-08-11T00:00:00Z"}});
                fs::write(Self::session(root, id), format!("{record}\n")).unwrap();
            }
        }
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/transport/migration-codex.py"),
            bin.join("codex"),
        )
        .unwrap();
        fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
        // Independent fixture controls for writer refusal; never inspect real homes.
        fs::write(bin.join("lsof"), "#!/bin/sh\nfor root; do :; done\nif [ -e \"$root/active-writer\" ]; then printf 'p12\\000f3\\000au\\000nfile\\000'; exit 0; fi\nexit 1\n").unwrap();
        fs::set_permissions(bin.join("lsof"), fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        Self {
            _temp: temp,
            local_home,
            remote_home,
            local,
            remote,
            path: std::env::join_paths(paths).unwrap(),
        }
    }

    fn session(root: &Path, id: &str) -> PathBuf {
        root.join(format!("sessions/2026/08/11/rollout-{id}.jsonl"))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::cargo_bin("agent-sync").unwrap();
        cmd.env("HOME", &self.local_home)
            .env("XDG_CACHE_HOME", self.local_home.join(".cache"))
            .env("XDG_DATA_HOME", self.local_home.join(".local/share"))
            .env("XDG_CONFIG_HOME", self.local_home.join(".config"))
            .env("AGENT_SYNC_TEST_REMOTE_HOME", &self.remote_home)
            .env("PATH", &self.path)
            .env_remove("AGENT_SYNC_CONFIG")
            .args(["migrate", "codex", "fixture"])
            .arg("--local-root")
            .arg(&self.local)
            .arg("--remote-root")
            .arg(&self.remote)
            .arg("--ssh")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transport/local-ssh.py"),
            );
        cmd
    }
}

#[test]
fn migration_preview_apply_scope_and_idempotency() {
    let fixture = Fixture::new();
    let before = fs::read(Fixture::session(&fixture.local, ID)).unwrap();
    fixture
        .command()
        .assert()
        .success()
        .stdout(predicate::str::contains("2 legacy sessions"));
    for root in [&fixture.local, &fixture.remote] {
        assert_eq!(fs::read(Fixture::session(root, ID)).unwrap(), before);
        assert!(!root.join("sync-backups").exists());
    }
    fixture
        .command()
        .arg("--apply")
        .assert()
        .failure()
        .stderr(predicate::str::contains("TTY or explicit --yes"));
    fixture
        .command()
        .args(["--thread", ID, "--apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Migration verified on both endpoints",
        ));
    for root in [&fixture.local, &fixture.remote] {
        assert!(
            fs::read_to_string(Fixture::session(root, ID))
                .unwrap()
                .contains("paginated")
        );
        assert!(
            !fs::read_to_string(Fixture::session(root, SECOND))
                .unwrap()
                .contains("paginated")
        );
        assert_eq!(
            fs::read_to_string(root.join("memories/MEMORY.md")).unwrap(),
            "keep memory\n"
        );
        assert_eq!(fs::read_dir(root.join("sync-backups")).unwrap().count(), 1);
    }
    fixture
        .command()
        .args(["--thread", ID, "--apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("already migrated"));
    for root in [&fixture.local, &fixture.remote] {
        assert_eq!(fs::read_dir(root.join("sync-backups")).unwrap().count(), 1);
    }
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .success();
    fixture
        .command()
        .assert()
        .success()
        .stdout(predicate::str::contains("already migrated"));
}

#[test]
fn writers_and_unknown_official_status_refuse_before_backup() {
    let fixture = Fixture::new();
    fs::write(fixture.remote.join("active-writer"), "").unwrap();
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "write descriptors block migration",
        ));
    assert!(!fixture.local.join("sync-backups").exists());
    assert!(!fixture.remote.join("sync-backups").exists());
    fs::remove_file(fixture.remote.join("active-writer")).unwrap();
    fs::write(fixture.remote.join("unknown-status"), "").unwrap();
    fixture
        .command()
        .assert()
        .failure()
        .stderr(predicate::str::contains("future_status"));
}

#[test]
fn failed_remote_migration_retains_backups_and_blocks_retry() {
    let fixture = Fixture::new();
    fs::write(fixture.remote.join("fail-migration"), "").unwrap();
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("recovery required"));
    for root in [&fixture.local, &fixture.remote] {
        assert_eq!(fs::read_dir(root.join("sync-backups")).unwrap().count(), 1);
    }
    fs::remove_file(fixture.remote.join("fail-migration")).unwrap();
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unfinished codex sync transaction",
        ));
    assert!(
        !fs::read_to_string(Fixture::session(&fixture.remote, ID))
            .unwrap()
            .contains("paginated")
    );
}

#[test]
fn migration_verification_rejects_unselected_content_changes() {
    let fixture = Fixture::new();
    fs::write(fixture.local.join("corrupt-memory"), "").unwrap();
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "migration changed unselected content",
        ));
    assert!(
        !fs::read_to_string(Fixture::session(&fixture.remote, ID))
            .unwrap()
            .contains("paginated")
    );
}

#[test]
fn migration_cli_rejects_unsafe_ids_and_unconfirmed_apply() {
    Command::cargo_bin("agent-sync")
        .unwrap()
        .args(["migrate", "codex", "mini", "--thread", "../../escape"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("thread must be a UUID"));
    Command::cargo_bin("agent-sync")
        .unwrap()
        .args(["migrate", "codex", "mini", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--apply"));
    Command::cargo_bin("agent-sync")
        .unwrap()
        .args(["migrate", "claude", "mini"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("only codex"));
}

#[test]
fn inspection_rejects_concurrent_changes_and_missing_runtime() {
    let fixture = Fixture::new();
    fs::write(fixture.local.join("mutate-inspect"), "").unwrap();
    fixture
        .command()
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "data changed during migration inspection",
        ));
    assert!(!fixture.local.join("sync-backups").exists());
    fs::remove_file(fixture.local.join("mutate-inspect")).unwrap();
    fs::write(fixture.remote.join("unsupported-runtime"), "").unwrap();
    fixture
        .command()
        .assert()
        .failure()
        .stderr(predicate::str::contains("update Codex if unavailable"));
}

#[test]
fn actual_thread_lock_blocks_migration() {
    use fs2::FileExt;
    let fixture = Fixture::new();
    fs::create_dir(fixture.remote.join("thread-writer-locks")).unwrap();
    let lock = fs::File::create(
        fixture
            .remote
            .join("thread-writer-locks")
            .join(format!("{ID}.lock")),
    )
    .unwrap();
    lock.lock_exclusive().unwrap();
    fixture
        .command()
        .args(["--apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "active Codex writers block migration",
        ));
    assert!(!fixture.local.join("sync-backups").exists());
}
