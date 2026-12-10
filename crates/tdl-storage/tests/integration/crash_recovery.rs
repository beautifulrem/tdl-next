use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use ring::digest;
use tdl_core::{Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_storage::{
    SecretBackendKind, SecretStore, StorageHandle, StorageOptions, compute_part_header_crc32,
};
use tempfile::tempdir;

const TOTAL_SIZE: u64 = 2 * 1024 * 1024;
const CHUNK_SIZE: u64 = 524_288;

fn deterministic_byte(pos: u64) -> u8 {
    ((pos.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8
}

fn fill_deterministic(offset: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| deterministic_byte(offset + i as u64))
        .collect()
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest::digest(&digest::SHA256, data).as_ref());
    out
}

fn expected_sha256() -> [u8; 32] {
    let all = fill_deterministic(0, TOTAL_SIZE as usize);
    sha256_bytes(&all)
}

fn write_part_range(path: &Path, offset: u64, data: &[u8]) {
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .expect("open .part");
    f.seek(SeekFrom::Start(offset)).expect("seek");
    f.write_all(data).expect("write .part");
    f.sync_all().expect("sync .part");
}

fn spawn_crash_child_and_kill(
    data_dir: &Path,
    part_path: &Path,
    dest_path: &Path,
    mode: &str,
    task_id: Option<TransferId>,
) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "crash_recovery::crash_child_driver",
        "--nocapture",
    ])
    .env("TDLN_STORAGE_CRASH_CHILD", "1")
    .env("TDLN_CRASH_DATA_DIR", data_dir)
    .env("TDLN_CRASH_PART_PATH", part_path)
    .env("TDLN_CRASH_DEST_PATH", dest_path)
    .env("TDLN_CRASH_MODE", mode)
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit());
    if let Some(id) = task_id {
        cmd.env("TDLN_CRASH_TASK_ID", id.to_string());
    }

    let mut child = cmd.spawn().expect("spawn crash child");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut ready = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child ready line");
        if n == 0 {
            break;
        }
        if line.trim_end().ends_with("READY_FOR_KILL") {
            ready = true;
            break;
        }
    }
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        panic!("child exited without printing READY_FOR_KILL");
    }

    // Let child perform active mid-flight WAL/part writes before SIGKILL.
    std::thread::sleep(Duration::from_millis(30));

    // Sends SIGKILL (kill -9) on Unix in 100% safe Rust.
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait child");
    assert!(!status.success(), "killed child must not exit 0");
}

#[test]
fn crash_child_driver() {
    if std::env::var_os("TDLN_STORAGE_CRASH_CHILD").is_none() {
        return;
    }

    let data_dir = PathBuf::from(std::env::var_os("TDLN_CRASH_DATA_DIR").expect("data_dir"));
    let part_path = PathBuf::from(std::env::var_os("TDLN_CRASH_PART_PATH").expect("part_path"));
    let dest_path = PathBuf::from(std::env::var_os("TDLN_CRASH_DEST_PATH").expect("dest_path"));
    let mode = std::env::var("TDLN_CRASH_MODE").expect("mode");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    rt.block_on(async move {
        let storage = StorageHandle::open(StorageOptions {
            bitmap_flush_interval: Duration::from_millis(15),
            bitmap_flush_batch_size: 2,
            ..StorageOptions::in_data_dir(&data_dir)
        })
        .await
        .expect("open storage");

        let task_id = match std::env::var("TDLN_CRASH_TASK_ID") {
            Ok(id_str) => {
                let id: TransferId = id_str.parse().expect("parse task_id");
                let existing = storage
                    .get_task(id)
                    .await
                    .expect("get")
                    .expect("task exists");
                if existing.state == TransferState::Paused
                    || existing.state == TransferState::Queued
                {
                    storage
                        .update_task_state(id, TransferState::Running, None, None, 2_000)
                        .await
                        .expect("resume running");
                }
                id
            }
            Err(_) => {
                let mut task = TransferTask::new(
                    Namespace::default(),
                    TransferKind::Download,
                    TOTAL_SIZE,
                    1_000,
                );
                task.destination = Some(dest_path.clone());
                task.staging_path = Some(part_path.clone());
                storage.upsert_task(&task).await.expect("upsert");
                storage
                    .update_task_state(task.id, TransferState::Running, None, None, 1_100)
                    .await
                    .expect("running");
                task.id
            }
        };

        let chunk_offset: u64 = match mode.as_str() {
            "cycle_0" => 0,
            "cycle_1" => CHUNK_SIZE,
            "cycle_2" => CHUNK_SIZE * 2,
            other => panic!("unknown crash mode {other}"),
        };

        let chunk_data = fill_deterministic(chunk_offset, CHUNK_SIZE as usize);
        write_part_range(&part_path, chunk_offset, &chunk_data);
        let crc = if chunk_offset == 0 {
            Some(compute_part_header_crc32(&chunk_data))
        } else {
            None
        };
        storage
            .mark_chunk_done(task_id, TOTAL_SIZE, chunk_offset, CHUNK_SIZE, crc, 1_500)
            .await
            .expect("mark durable chunk");
        storage.flush().await.expect("flush durable chunk");

        // Notify parent that durable baseline is written, then stream uncommitted/in-flight writes until SIGKILL.
        println!("READY_FOR_KILL");
        let _ = std::io::stdout().flush();

        let mut cursor = chunk_offset + CHUNK_SIZE;
        let mut ts = 1_600i64;
        loop {
            if cursor < TOTAL_SIZE {
                let len = 4096u64.min(TOTAL_SIZE - cursor);
                let data = fill_deterministic(cursor, len as usize);
                write_part_range(&part_path, cursor, &data);
                let _ = storage
                    .mark_chunk_done(task_id, TOTAL_SIZE, cursor, len, None, ts)
                    .await;
                cursor += len;
                ts += 10;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
}

#[cfg(unix)]
#[test]
fn umask_child_driver() {
    if std::env::var_os("TDLN_STORAGE_UMASK_CHILD").is_none() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use tdl_storage::{BackupManager, BackupOptions};

    let dir = PathBuf::from(std::env::var_os("TDLN_UMASK_DIR").expect("dir"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");

    rt.block_on(async move {
        let storage = StorageHandle::open_in_dir(&dir)
            .await
            .expect("open storage");
        let secrets = SecretStore::open_auto(&dir).expect("open auto secret store");
        assert_eq!(
            secrets.status().active_backend,
            SecretBackendKind::EncryptedFile,
            "headless DBUS='' / TDLN_DISABLE_KEYRING=1 must select EncryptedFile even on macOS"
        );

        let ns = Namespace::default();
        let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
        storage.upsert_task(&task).await.expect("upsert");
        storage
            .mark_chunk_done(task.id, 4096, 0, 4096, None, 200)
            .await
            .expect("mark");
        storage.flush().await.expect("flush");

        let creds = tdl_storage::AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(77),
            app_id: 2040,
            app_hash: zeroize::Zeroizing::new("secret_hash".to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: std::collections::BTreeMap::from([(
                2,
                zeroize::Zeroizing::new([0x55; 256]),
            )]),
            proxy_password: None,
        };
        secrets.store_account(&creds).expect("store creds");

        let bak_path = dir.join("test.backup.tdln");
        let bundle = BackupManager::export_bundle(&storage, &secrets)
            .await
            .expect("export bundle");
        BackupManager::write_backup(&bundle, &bak_path, &BackupOptions::default())
            .expect("write backup");

        // Verify strict 0o700 dir and 0o600 files even under umask 0000!
        assert_eq!(
            fs::metadata(&dir).expect("dir").permissions().mode() & 0o777,
            0o700
        );
        for file_path in [
            dir.join("tdln.sqlite"),
            dir.join("tdln.sqlite-wal"),
            dir.join("tdln.sqlite-shm"),
            dir.join("vault.enc"),
            dir.join("vault.key"),
            bak_path,
        ] {
            if file_path.exists() {
                let mode = fs::metadata(&file_path).expect("file").permissions().mode() & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected 0600 on '{}' under umask 0000, got {mode:04o}",
                    file_path.display()
                );
            }
        }

        storage.shutdown().await.expect("shutdown");
    });
    println!("CHILD-OK umask_child_driver");
}

#[tokio::test]
async fn sigkill_repeated_cycles_preserve_integrity_to_completion() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data_cycles");
    let part_path = tmp.path().join("multi.bin.part");
    let dest_path = tmp.path().join("multi.bin");

    // Cycle 0: the killed task survives in the WAL and reconciles to Paused with its part kept.
    spawn_crash_child_and_kill(&data_dir, &part_path, &dest_path, "cycle_0", None);
    let task_id = {
        let storage = StorageHandle::open_in_dir(&data_dir).await.expect("open 0");
        assert_eq!(storage.journal_mode().await.expect("wal"), "wal");
        assert_eq!(storage.integrity_check().await.expect("ok 0"), "ok");
        let rep = storage.reconcile_on_startup(5_000).await.expect("rec 0");
        assert_eq!(rep.paused_interrupted.len(), 1);
        assert_eq!(rep.preserved_for_resume.len(), 1);
        let id = rep.paused_interrupted[0];
        let t = storage.get_task(id).await.expect("get").expect("exists");
        assert_eq!(t.state, TransferState::Paused);
        assert!(
            t.last_error
                .as_deref()
                .unwrap_or("")
                .contains("unexpected shutdown")
        );
        assert!(t.bitmap.completed_bytes() >= CHUNK_SIZE);
        storage.shutdown().await.expect("sd 0");
        id
    };

    // Cycle 1
    spawn_crash_child_and_kill(&data_dir, &part_path, &dest_path, "cycle_1", Some(task_id));
    {
        let storage = StorageHandle::open_in_dir(&data_dir).await.expect("open 1");
        assert_eq!(storage.integrity_check().await.expect("ok 1"), "ok");
        let rep = storage.reconcile_on_startup(6_000).await.expect("rec 1");
        assert_eq!(rep.paused_interrupted, vec![task_id]);
        let t = storage
            .get_task(task_id)
            .await
            .expect("get")
            .expect("exists");
        assert!(t.bitmap.completed_bytes() >= CHUNK_SIZE * 2);
        storage.shutdown().await.expect("sd 1");
    }

    // Cycle 2
    spawn_crash_child_and_kill(&data_dir, &part_path, &dest_path, "cycle_2", Some(task_id));
    let storage = StorageHandle::open_in_dir(&data_dir).await.expect("open 2");
    assert_eq!(storage.integrity_check().await.expect("ok 2"), "ok");
    let rep = storage.reconcile_on_startup(7_000).await.expect("rec 2");
    assert_eq!(rep.paused_interrupted, vec![task_id]);

    let t = storage
        .get_task(task_id)
        .await
        .expect("get")
        .expect("exists");
    assert!(t.bitmap.completed_bytes() >= CHUNK_SIZE * 3);

    // Finish remaining ranges
    for gap in t.bitmap.missing_ranges() {
        let len = usize::try_from(gap.len()).expect("len");
        let buf = fill_deterministic(gap.start, len);
        write_part_range(&part_path, gap.start, &buf);
        storage
            .mark_chunk_done(task_id, TOTAL_SIZE, gap.start, gap.len(), None, 8_000)
            .await
            .expect("mark");
    }
    storage
        .update_task_state(task_id, TransferState::Running, None, None, 8_100)
        .await
        .expect("running");
    fs::rename(&part_path, &dest_path).expect("rename");
    storage
        .update_task_state(task_id, TransferState::Completed, None, None, 8_200)
        .await
        .expect("completed");

    let actual_hash = sha256_bytes(&fs::read(&dest_path).expect("read dest"));
    assert_eq!(actual_hash, expected_sha256());

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_handles_missing_corrupt_finalized_and_symlink_part_files() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("reconcile_cases");
    let storage = StorageHandle::open_in_dir(&data_dir).await.expect("open");
    let ns = Namespace::default();

    // Case 1: Missing .part resets bitmap
    let mut t_missing = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_missing.staging_path = Some(tmp.path().join("missing.part"));
    t_missing.destination = Some(tmp.path().join("missing.bin"));
    storage.upsert_task(&t_missing).await.expect("upsert");
    storage
        .mark_chunk_done(t_missing.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");

    // Case 2: Corrupted header / truncated .part resets bitmap
    let corrupt_part = tmp.path().join("corrupt.part");
    let orig = fill_deterministic(0, 8192);
    write_part_range(&corrupt_part, 0, &orig);
    let mut t_corrupt = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_corrupt.staging_path = Some(corrupt_part.clone());
    t_corrupt.destination = Some(tmp.path().join("corrupt.bin"));
    storage
        .upsert_task_with_crc(&t_corrupt, Some(compute_part_header_crc32(&orig)))
        .await
        .expect("upsert");
    storage
        .mark_chunk_done(t_corrupt.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    // Overwrite .part with corrupted header bytes (even shorter than 4096)
    fs::write(&corrupt_part, b"CORRUPTED_PART_HEADER").expect("corrupt part");

    // Case 3: Header CRC mismatch with matching size also resets bitmap
    let crc_mismatch_part = tmp.path().join("crc_mismatch.part");
    write_part_range(&crc_mismatch_part, 0, &orig);
    let mut t_crc = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_crc.staging_path = Some(crc_mismatch_part.clone());
    t_crc.destination = Some(tmp.path().join("crc_mismatch.bin"));
    storage
        .upsert_task_with_crc(&t_crc, Some(compute_part_header_crc32(&orig)))
        .await
        .expect("upsert");
    storage
        .mark_chunk_done(t_crc.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    let mut tampered = orig.clone();
    tampered[123] ^= 0xAA;
    write_part_range(&crc_mismatch_part, 0, &tampered);

    // Case 4: Already-finalized destination transitions cleanly to Completed
    let fin_dest = tmp.path().join("finalized.bin");
    fs::write(&fin_dest, &orig).expect("write dest");
    let mut t_fin = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_fin.staging_path = Some(tmp.path().join("finalized.bin.part")); // does not exist
    t_fin.destination = Some(fin_dest);
    storage.upsert_task(&t_fin).await.expect("upsert");
    storage
        .mark_chunk_done(t_fin.id, 8192, 0, 8192, None, 110)
        .await
        .expect("mark complete");

    // Case 5 (Unix): Symlink .part fails task without touching target
    #[cfg(unix)]
    let (t_sym_id, outside_target) = {
        let outside = tmp.path().join("outside_secret.txt");
        fs::write(&outside, b"DO_NOT_MODIFY").expect("write outside");
        let sym_part = tmp.path().join("evil.part");
        std::os::unix::fs::symlink(&outside, &sym_part).expect("symlink");
        let mut t_sym = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
        t_sym.staging_path = Some(sym_part);
        t_sym.destination = Some(tmp.path().join("evil.bin"));
        storage.upsert_task(&t_sym).await.expect("upsert");
        (t_sym.id, outside)
    };

    let rep = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert!(rep.bitmaps_reset.contains(&t_missing.id));
    assert!(rep.bitmaps_reset.contains(&t_corrupt.id));
    assert!(rep.bitmaps_reset.contains(&t_crc.id));
    assert!(rep.finalized_completed.contains(&t_fin.id));

    assert_eq!(
        storage
            .get_resume_bitmap(t_missing.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_resume_bitmap(t_corrupt.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_resume_bitmap(t_crc.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_task(t_fin.id)
            .await
            .expect("get")
            .expect("task")
            .state,
        TransferState::Completed
    );

    #[cfg(unix)]
    {
        assert!(rep.failed_unsafe_paths.contains(&t_sym_id));
        assert_eq!(
            storage
                .get_task(t_sym_id)
                .await
                .expect("get")
                .expect("task")
                .state,
            TransferState::Failed
        );
        assert_eq!(
            fs::read(&outside_target).expect("outside"),
            b"DO_NOT_MODIFY"
        );
    }

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_checks_the_recorded_checksum_of_a_finalized_file() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let ns = Namespace::default();
    let orig = fill_deterministic(0, 8192);
    let mut different = orig.clone();
    different[0] ^= 1;
    let crc = compute_part_header_crc32(&orig);

    let matched_dest = tmp.path().join("matched.bin");
    fs::write(&matched_dest, &orig).expect("write matched");
    let mut t_matched = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_matched.state = TransferState::Running;
    t_matched.staging_path = Some(tmp.path().join("matched.bin.part"));
    t_matched.destination = Some(matched_dest);
    storage.upsert_task(&t_matched).await.expect("upsert");
    storage
        .mark_chunk_done(t_matched.id, 8192, 0, 8192, Some(crc), 110)
        .await
        .expect("mark complete");

    let mismatched_dest = tmp.path().join("mismatched.bin");
    fs::write(&mismatched_dest, &different).expect("write mismatched");
    let mut t_mismatched = TransferTask::new(ns, TransferKind::Download, 8192, 100);
    t_mismatched.state = TransferState::Running;
    t_mismatched.staging_path = Some(tmp.path().join("mismatched.bin.part"));
    t_mismatched.destination = Some(mismatched_dest);
    storage.upsert_task(&t_mismatched).await.expect("upsert");
    storage
        .mark_chunk_done(t_mismatched.id, 8192, 0, 8192, Some(crc), 110)
        .await
        .expect("mark complete");

    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(report.finalized_completed, [t_matched.id]);
    assert_eq!(report.bitmaps_reset, [t_mismatched.id]);
    let matched = storage
        .get_task(t_matched.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(matched.state, TransferState::Completed);
    let mismatched = storage
        .get_task(t_mismatched.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(mismatched.state, TransferState::Paused);
    assert_eq!(
        storage
            .get_resume_bitmap(t_mismatched.id)
            .await
            .expect("read bitmap")
            .expect("bitmap")
            .completed_bytes(),
        0
    );
    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_rejects_non_regular_files_before_recording_progress() {
    use std::os::unix::net::UnixListener;

    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let socket_path = tmp.path().join("special");
    let _listener = UnixListener::bind(&socket_path).expect("bind socket");

    let mut t_dest = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    t_dest.staging_path = Some(tmp.path().join("dest_missing.part"));
    t_dest.destination = Some(socket_path.clone());
    storage.upsert_task(&t_dest).await.expect("upsert");

    let mut t_staging = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    t_staging.staging_path = Some(socket_path);
    t_staging.destination = Some(tmp.path().join("staged.bin"));
    storage.upsert_task(&t_staging).await.expect("upsert");

    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(report.failed_unsafe_paths.len(), 2);
    assert!(report.failed_unsafe_paths.contains(&t_dest.id));
    assert!(report.failed_unsafe_paths.contains(&t_staging.id));
    let dest_task = storage
        .get_task(t_dest.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(dest_task.state, TransferState::Failed);
    let staging_task = storage
        .get_task(t_staging.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(staging_task.state, TransferState::Failed);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_resets_a_recorded_header_without_a_checksum() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let part = tmp.path().join("header.part");
    fs::write(&part, [42u8; 4096]).expect("write partial data");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.staging_path = Some(part);
    storage.upsert_task(&task).await.expect("upsert");
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert!(report.bitmaps_reset.contains(&task.id));
    assert_eq!(
        storage
            .get_resume_bitmap(task.id)
            .await
            .expect("read bitmap")
            .expect("bitmap")
            .completed_bytes(),
        0
    );
    storage.shutdown().await.expect("shutdown");
}

fn history_states(db_path: &Path, task_id: TransferId) -> Vec<String> {
    let conn = rusqlite::Connection::open(db_path).expect("ext open");
    let mut stmt = conn
        .prepare("SELECT final_state FROM transfer_history WHERE task_id = ?1 ORDER BY id;")
        .expect("prepare");
    stmt.query_map([task_id.to_string()], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

#[tokio::test]
async fn reconcile_walks_paused_and_failed_tasks_to_their_final_state() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("open");
    let ns = Namespace::default();

    // A paused download whose `.part` path is a directory fails through Queued.
    let dir_part = tmp.path().join("dir.part");
    fs::create_dir(&dir_part).expect("dir at staging path");
    let mut t_unsafe = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_unsafe.state = TransferState::Paused;
    t_unsafe.staging_path = Some(dir_part);
    t_unsafe.destination = Some(tmp.path().join("dir.bin"));
    storage.upsert_task(&t_unsafe).await.expect("upsert unsafe");

    // A failed download whose destination is already finalized completes through Queued and
    // Running.
    let orig = fill_deterministic(0, 8192);
    let fin_dest = tmp.path().join("failed_fin.bin");
    fs::write(&fin_dest, &orig).expect("write dest");
    let mut t_fin = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_fin.state = TransferState::Failed;
    t_fin.attempt = 2;
    t_fin.last_error = Some("network dropped".to_string());
    t_fin.staging_path = Some(tmp.path().join("failed_fin.bin.part"));
    t_fin.destination = Some(fin_dest);
    storage.upsert_task(&t_fin).await.expect("upsert finalized");
    storage
        .mark_chunk_done(t_fin.id, 8192, 0, 8192, None, 110)
        .await
        .expect("mark complete");

    let rep = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(rep.failed_unsafe_paths, vec![t_unsafe.id]);
    assert_eq!(rep.finalized_completed, vec![t_fin.id]);

    let unsafe_task = storage
        .get_task(t_unsafe.id)
        .await
        .expect("get unsafe")
        .expect("unsafe task");
    assert_eq!(unsafe_task.state, TransferState::Failed);
    assert_eq!(
        unsafe_task.last_error.as_deref(),
        Some("unsafe non-regular file at transfer path")
    );
    assert_eq!(unsafe_task.updated_at_ms, 500);
    assert_eq!(history_states(storage.db_path(), t_unsafe.id), ["failed"]);

    let fin_task = storage
        .get_task(t_fin.id)
        .await
        .expect("get finalized")
        .expect("finalized task");
    assert_eq!(fin_task.state, TransferState::Completed);
    assert_eq!(fin_task.attempt, 3);
    assert_eq!(fin_task.last_error, None);
    assert_eq!(history_states(storage.db_path(), t_fin.id), ["completed"]);

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_failing_mid_walk_leaves_the_task_in_its_original_state() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("open");

    let dir_part = tmp.path().join("dir.part");
    fs::create_dir(&dir_part).expect("dir at staging path");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Paused;
    task.staging_path = Some(dir_part);
    task.destination = Some(tmp.path().join("dir.bin"));
    storage.upsert_task(&task).await.expect("upsert");

    // Reject the last hop of the Paused -> Queued -> Failed walk.
    rusqlite::Connection::open(storage.db_path())
        .expect("ext open")
        .execute_batch(
            "PRAGMA busy_timeout = 5000;
             CREATE TRIGGER reject_failed BEFORE UPDATE ON tasks WHEN NEW.state = 'failed'
             BEGIN SELECT RAISE(ABORT, 'failed state rejected'); END;",
        )
        .expect("reject failed state");

    assert!(
        storage.reconcile_on_startup(500).await.is_err(),
        "the rejected hop must fail reconcile"
    );
    let stored = storage.get_task(task.id).await.expect("get").expect("task");
    assert_eq!(
        stored.state,
        TransferState::Paused,
        "a failed walk must not leave the task in an intermediate state"
    );
    assert_eq!(stored.updated_at_ms, task.updated_at_ms);

    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[test]
fn umask_0000_and_headless_dbus_env_enforces_strict_permissions_and_encrypted_vault() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("umask_sandbox");
    let exe = std::env::current_exe().expect("current_exe");

    let mut umask_child = Command::new("sh");
    umask_child
        .arg("-c")
        .arg("umask 0000 && exec \"$1\" --exact crash_recovery::umask_child_driver --nocapture")
        .arg("sh")
        .arg(&exe)
        .env("TDLN_STORAGE_UMASK_CHILD", "1")
        .env("TDLN_UMASK_DIR", &dir)
        .env("DBUS_SESSION_BUS_ADDRESS", "")
        .env_remove("TDLN_DISABLE_KEYRING");
    assert_child_test_ran(umask_child, "umask_child_driver");
}

#[test]
fn argon2id_passphrase_vault_subprocess_roundtrips_without_vault_key() {
    let tmp = tempdir().expect("tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let argon_dir = tmp.path().join("argon_sandbox");
    let mut argon_child = Command::new(&exe);
    argon_child
        .args([
            "--exact",
            "crash_recovery::argon_vault_child_driver",
            "--nocapture",
        ])
        .env("TDLN_STORAGE_ARGON_CHILD", "1")
        .env("TDLN_ARGON_DIR", &argon_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_VAULT_PASSPHRASE", "my-strong-vault-pass");
    assert_child_test_ran(argon_child, "argon_vault_child_driver");
}

/// Runs `child`, a re-run of this binary filtered to the test `name`, and checks that test ran
/// to its end. libtest exits 0 when `--exact` matches nothing, so the exit status alone would
/// pass a renamed or moved child without running it; the child prints `CHILD-OK <name>` last.
fn assert_child_test_ran(mut child: Command, name: &str) {
    let out = child
        .output()
        .unwrap_or_else(|e| panic!("spawn {name}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{name} failed: {}\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    // libtest may print `test <path> ... ` on the same line first (`RUST_TEST_THREADS=1`).
    let sentinel = format!("CHILD-OK {name}");
    assert!(
        stdout.lines().any(|line| line.ends_with(&sentinel)),
        "{name} never ran to its end (no `{sentinel}` line); stdout:\n{stdout}"
    );
}

#[test]
fn argon_vault_child_driver() {
    if std::env::var_os("TDLN_STORAGE_ARGON_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_ARGON_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    assert_eq!(
        store.status().active_backend,
        SecretBackendKind::EncryptedFile
    );
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    store.store_serve_token(&ns, &tok).expect("store");
    assert!(
        !dir.join("vault.key").exists(),
        "Argon2id mode should not write vault.key"
    );
    let loaded = store.load_serve_token(&ns).expect("load");
    assert_eq!(loaded, tok);
    println!("CHILD-OK argon_vault_child_driver");
}

fn vault_child_command(test_name: &str, dir: &Path, passphrase: Option<&str>) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("current_exe"));
    command
        .args(["--exact", test_name, "--nocapture"])
        .env("TDLN_STORAGE_VAULT_CHILD", "1")
        .env("TDLN_STORAGE_ARGON_CHILD", "1")
        .env("TDLN_VAULT_DIR", dir)
        .env("TDLN_ARGON_DIR", dir)
        .env("TDLN_DISABLE_KEYRING", "1");
    if let Some(passphrase) = passphrase {
        command.env("TDLN_VAULT_PASSPHRASE", passphrase);
    } else {
        command.env_remove("TDLN_VAULT_PASSPHRASE");
    }
    command
}

#[test]
fn keyfile_vault_rejects_passphrase_rewrite_without_mutation() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("keyfile_vault");
    assert_child_test_ran(
        vault_child_command("crash_recovery::keyfile_vault_child_driver", &dir, None),
        "keyfile_vault_child_driver",
    );
    let vault_path = dir.join("vault.enc");
    let before = fs::read(&vault_path).expect("read vault before");

    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault_kdf_mismatch_child_driver",
            &dir,
            Some("different-passphrase"),
        ),
        "vault_kdf_mismatch_child_driver",
    );
    assert_eq!(fs::read(&vault_path).expect("read vault after"), before);
}

#[test]
fn argon_vault_rejects_keyfile_rewrite_without_mutation() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("argon_vault");
    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::argon_vault_child_driver",
            &dir,
            Some("my-strong-vault-pass"),
        ),
        "argon_vault_child_driver",
    );
    let vault_path = dir.join("vault.enc");
    let before = fs::read(&vault_path).expect("read vault before");

    assert_child_test_ran(
        vault_child_command(
            "crash_recovery::vault_kdf_mismatch_child_driver",
            &dir,
            None,
        ),
        "vault_kdf_mismatch_child_driver",
    );
    assert_eq!(fs::read(&vault_path).expect("read vault after"), before);
}

#[test]
fn keyfile_vault_child_driver() {
    if std::env::var_os("TDLN_STORAGE_VAULT_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_VAULT_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    store.store_serve_token(&ns, &tok).expect("store");
    assert!(
        dir.join("vault.key").exists(),
        "keyfile mode must write vault.key"
    );
    println!("CHILD-OK keyfile_vault_child_driver");
}

#[test]
fn vault_kdf_mismatch_child_driver() {
    if std::env::var_os("TDLN_STORAGE_VAULT_CHILD").is_none() {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("TDLN_VAULT_DIR").expect("dir"));
    let store = SecretStore::open_auto(&dir).expect("open auto");
    let ns = Namespace::default();
    let tok = tdl_storage::ServeAuthToken::generate().expect("gen");
    let err = store
        .store_serve_token(&ns, &tok)
        .expect_err("KDF mismatch must reject write");
    let message = err.to_string();
    assert!(
        message.contains("explicit vault migration required")
            || message.contains("requires TDLN_VAULT_PASSPHRASE"),
        "unexpected error: {err}"
    );
    println!("CHILD-OK vault_kdf_mismatch_child_driver");
}
