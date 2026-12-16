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

mod reconcile;
mod vault;
