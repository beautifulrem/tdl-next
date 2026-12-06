use std::path::Path;
use std::sync::atomic::Ordering;

use rusqlite::Connection;
use tokio::sync::oneshot;

use super::session::{
    delete_app_metadata_tx, delete_namespace_tx, import_prepared_tx, save_app_metadata_tx,
    save_dc_endpoints_tx, save_session_split_tx, upsert_namespace_profile_tx, upsert_peers_tx,
};
use super::tasks::{reset_bitmap_tx, update_task_media_tx, update_task_state_tx, upsert_task_tx};
use super::{WriteCommand, WriterConfig};
use crate::error::StorageError;
use crate::fs_sec::enforce_db_sidecar_permissions;

pub(super) fn maybe_enforce_sidecar_permissions(
    db_path: &Path,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    if *sidecar_ready {
        return Ok(());
    }
    enforce_db_sidecar_permissions(db_path)?;
    let wal_path = crate::fs_sec::sidecar_path(db_path, "-wal");
    let shm_path = crate::fs_sec::sidecar_path(db_path, "-shm");
    if wal_path.exists() && shm_path.exists() {
        *sidecar_ready = true;
    }
    Ok(())
}

fn finish_write<T>(
    res: Result<T, StorageError>,
    reply: oneshot::Sender<Result<T, StorageError>>,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) {
    if res.is_ok() {
        cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
        let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
    }
    let _ = reply.send(res);
}

pub(super) fn handle_immediate_command(
    conn: &mut Connection,
    cmd: WriteCommand,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) {
    match cmd {
        WriteCommand::UpsertNamespaceProfile { record, reply } => {
            let res = upsert_namespace_profile_tx(conn, &record);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::DeleteNamespace { namespace, reply } => {
            let res = delete_namespace_tx(conn, &namespace, &cfg.overlay, &cfg.flush_seq);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::UpsertTask {
            task,
            part_header_crc32,
            reply,
        } => {
            let res = upsert_task_tx(conn, &task, part_header_crc32, &cfg.overlay, &cfg.flush_seq);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::UpdateTaskState {
            id,
            via,
            next,
            last_error,
            rate_limit_until_ms,
            now_ms,
            reply,
        } => {
            let res = update_task_state_tx(
                conn,
                id,
                &via,
                next,
                last_error,
                rate_limit_until_ms,
                now_ms,
            );
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::UpdateTaskMedia {
            id,
            media,
            total_size,
            part_header_crc32,
            now_ms,
            reply,
        } => {
            let res = update_task_media_tx(
                conn,
                id,
                &media,
                total_size,
                part_header_crc32,
                now_ms,
                &cfg.overlay,
                &cfg.flush_seq,
            );
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::ResetBitmap {
            task_id,
            total_size,
            now_ms,
            reply,
        } => {
            let res = reset_bitmap_tx(
                conn,
                task_id,
                total_size,
                now_ms,
                &cfg.overlay,
                &cfg.flush_seq,
            );
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::UpsertPeers {
            namespace,
            peers,
            now_ms,
            reply,
        } => {
            let res = upsert_peers_tx(conn, &namespace, &peers, now_ms);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::SaveDcEndpoints {
            namespace,
            endpoints,
            now_ms,
            reply,
        } => {
            let res = save_dc_endpoints_tx(conn, &namespace, &endpoints, now_ms);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::SaveAppMetadata {
            key,
            value_json,
            now_ms,
            reply,
        } => {
            let res = save_app_metadata_tx(conn, &key, &value_json, now_ms);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::DeleteAppMetadata { key, reply } => {
            let res = delete_app_metadata_tx(conn, &key);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::SaveSessionSplit {
            namespace,
            session,
            peers,
            now_ms,
            reply,
        } => {
            let res = save_session_split_tx(conn, &namespace, &session, &peers, now_ms);
            finish_write(res, reply, cfg, sidecar_ready);
        }
        WriteCommand::ImportPrepared {
            items,
            now_ms,
            reply,
        } => {
            finish_write(
                import_prepared_tx(conn, items, now_ms),
                reply,
                cfg,
                sidecar_ready,
            );
        }
        WriteCommand::Flush { reply } => {
            let _ = reply.send(maybe_enforce_sidecar_permissions(
                &cfg.db_path,
                sidecar_ready,
            ));
        }
        WriteCommand::MarkChunkDone { .. } | WriteCommand::Shutdown { .. } => {}
    }
}

pub(super) fn reply_flush_error(cmd: WriteCommand, err: StorageError) {
    match cmd {
        WriteCommand::UpsertNamespaceProfile { reply, .. }
        | WriteCommand::DeleteNamespace { reply, .. }
        | WriteCommand::UpsertTask { reply, .. }
        | WriteCommand::UpdateTaskMedia { reply, .. }
        | WriteCommand::ResetBitmap { reply, .. }
        | WriteCommand::UpsertPeers { reply, .. }
        | WriteCommand::SaveDcEndpoints { reply, .. }
        | WriteCommand::SaveAppMetadata { reply, .. }
        | WriteCommand::DeleteAppMetadata { reply, .. }
        | WriteCommand::SaveSessionSplit { reply, .. }
        | WriteCommand::ImportPrepared { reply, .. }
        | WriteCommand::Flush { reply }
        | WriteCommand::Shutdown { reply } => {
            let _ = reply.send(Err(err));
        }
        WriteCommand::UpdateTaskState { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WriteCommand::MarkChunkDone { .. } => {}
    }
}

pub(super) fn checkpoint_truncate_impl(
    conn: &Connection,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    cfg.metrics
        .wal_checkpoint_count
        .fetch_add(1, Ordering::Relaxed);
    *sidecar_ready = false;
    enforce_db_sidecar_permissions(&cfg.db_path)?;
    Ok(())
}
