use std::sync::atomic::AtomicU64;

use rusqlite::{Connection, params};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::SnapshotUpdatesState;

use super::tasks::ensure_namespace_in_tx;
use super::{
    OverlayMap, PreparedSession, SeqGuard, SessionWrite, require_one_row, with_immediate_tx,
};
use crate::error::StorageError;
use crate::models::SessionRevision;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, peer_kind_to_str, revision_key,
};
use crate::queries::query_namespace;
use crate::secrets::PriorAuthKeys;

fn upsert_namespace_profile_in_tx(
    tx: &Connection,
    rec: &NamespaceRecord,
) -> Result<(), StorageError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO namespaces (
             namespace, app_kind, api_id, home_dc, user_id, username, first_name, last_name,
             is_bot, secret_ref, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(namespace) DO UPDATE SET
             app_kind = excluded.app_kind,
             api_id = excluded.api_id,
             home_dc = excluded.home_dc,
             user_id = excluded.user_id,
             username = excluded.username,
             first_name = excluded.first_name,
             last_name = excluded.last_name,
             is_bot = excluded.is_bot,
             secret_ref = excluded.secret_ref,
             updated_at_ms = excluded.updated_at_ms;",
    )?;
    stmt.execute(params![
        rec.namespace.as_str(),
        rec.app_kind,
        rec.api_id,
        rec.home_dc,
        rec.user_id,
        rec.username,
        rec.first_name,
        rec.last_name,
        i64::from(rec.is_bot),
        rec.secret_ref,
        rec.created_at_ms,
        rec.updated_at_ms,
    ])
    .and_then(require_one_row)?;
    Ok(())
}

pub(crate) fn upsert_namespace_profile_tx(
    conn: &mut Connection,
    rec: &NamespaceRecord,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| upsert_namespace_profile_in_tx(tx, rec))
}

pub(crate) fn backfill_profile_tx(
    conn: &mut Connection,
    namespace: &Namespace,
    user: &tdl_protocol::UserSummary,
    now_ms: i64,
) -> Result<(), StorageError> {
    // The RPC that supplied this profile may have raced a logout or a restore.
    conn.prepare_cached(
        "UPDATE namespaces
         SET username = ?1, first_name = ?2, last_name = ?3, is_bot = ?4, updated_at_ms = ?5
         WHERE namespace = ?6 AND user_id = ?7 AND username IS NULL AND first_name IS NULL;",
    )?
    .execute(params![
        user.username,
        user.first_name,
        user.last_name,
        user.is_bot,
        now_ms,
        namespace.as_str(),
        user.id,
    ])?;
    Ok(())
}

fn delete_namespace_upload_idem_in_tx(tx: &Connection, ns: &Namespace) -> Result<(), StorageError> {
    let lower = format!("upload_idem:{}:", ns.as_str());
    let upper = format!("upload_idem:{};", ns.as_str());
    let mut stmt = tx.prepare_cached("DELETE FROM app_metadata WHERE key >= ?1 AND key < ?2;")?;
    stmt.execute(params![lower, upper])?;
    Ok(())
}

fn delete_namespace_upload_state_in_tx(
    tx: &Connection,
    ns: &Namespace,
) -> Result<(), StorageError> {
    tx.execute(
        "DELETE FROM app_metadata
         WHERE key IN (
             SELECT 'upload_state:' || id FROM tasks WHERE namespace = ?1 AND kind = 'upload'
         );",
        params![ns.as_str()],
    )?;
    Ok(())
}

// Transfer rows carry account-specific media references, message ids and local paths.
// Forget them with the old account without touching files in the download directory.
fn delete_namespace_transfers_in_tx(
    tx: &Connection,
    ns: &Namespace,
) -> Result<Vec<TransferId>, StorageError> {
    let mut task_ids: Vec<TransferId> = Vec::new();
    {
        let mut stmt = tx.prepare_cached("SELECT id FROM tasks WHERE namespace = ?1;")?;
        let rows = stmt.query_map(params![ns.as_str()], |row| row.get::<_, String>(0))?;
        for r in rows {
            if let Ok(id) = r?.parse::<TransferId>() {
                task_ids.push(id);
            }
        }
    }
    tx.execute(
        "DELETE FROM app_metadata
         WHERE key IN (
             SELECT 'upload_state:' || id FROM tasks WHERE namespace = ?1
             UNION ALL
             SELECT 'dl_retry:' || id FROM tasks WHERE namespace = ?1
             UNION ALL
             SELECT 'task_started:' || id FROM tasks WHERE namespace = ?1
             UNION ALL
             SELECT 'download_rewrite:' || id FROM tasks WHERE namespace = ?1
             UNION ALL
             SELECT 'upload_retry:' || id FROM tasks WHERE namespace = ?1
         );",
        params![ns.as_str()],
    )?;
    for &id in &task_ids {
        crate::chunk_checks::clear(tx, id)?;
    }
    delete_namespace_upload_idem_in_tx(tx, ns)?;
    tx.execute(
        "DELETE FROM transfer_history WHERE namespace = ?1;",
        [ns.as_str()],
    )?;
    tx.execute("DELETE FROM tasks WHERE namespace = ?1;", [ns.as_str()])?;
    Ok(task_ids)
}

pub(crate) fn delete_namespace_tx(
    conn: &mut Connection,
    ns: &Namespace,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let task_ids = delete_namespace_transfers_in_tx(&tx, ns)?;
    tx.execute(
        "DELETE FROM app_metadata WHERE key = ?1",
        [revision_key(ns)],
    )?;
    {
        let mut audit_stmt = tx.prepare_cached("DELETE FROM config_audit WHERE namespace = ?1;")?;
        audit_stmt.execute(params![ns.as_str()])?;
    }
    {
        let mut stmt = tx.prepare_cached("DELETE FROM namespaces WHERE namespace = ?1;")?;
        stmt.execute(params![ns.as_str()])?;
    }
    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;

    if !task_ids.is_empty() {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        for id in task_ids {
            guard.remove(&id);
        }
    }
    Ok(())
}

fn delete_peers_in_tx(tx: &Connection, ns: &Namespace) -> Result<(), StorageError> {
    let mut stmt = tx.prepare_cached("DELETE FROM peer_cache WHERE namespace = ?1;")?;
    stmt.execute(params![ns.as_str()])?;
    Ok(())
}

fn delete_updates_state_in_tx(tx: &Connection, ns: &Namespace) -> Result<(), StorageError> {
    {
        let mut del_u = tx.prepare_cached("DELETE FROM updates_state WHERE namespace = ?1;")?;
        del_u.execute(params![ns.as_str()])?;
    }
    {
        let mut del_c =
            tx.prepare_cached("DELETE FROM channel_updates_state WHERE namespace = ?1;")?;
        del_c.execute(params![ns.as_str()])?;
    }
    Ok(())
}

fn upsert_peers_in_tx(
    tx: &Connection,
    ns: &Namespace,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    if peers.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO peer_cache (
             namespace, peer_kind, peer_id, access_hash, bot, is_self,
             username, title, phone, contacts_hash, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(namespace, peer_kind, peer_id) DO UPDATE SET
             access_hash = COALESCE(excluded.access_hash, peer_cache.access_hash),
             bot = COALESCE(excluded.bot, peer_cache.bot),
             is_self = COALESCE(excluded.is_self, peer_cache.is_self),
             username = COALESCE(excluded.username, peer_cache.username),
             title = COALESCE(excluded.title, peer_cache.title),
             phone = COALESCE(excluded.phone, peer_cache.phone),
             contacts_hash = COALESCE(excluded.contacts_hash, peer_cache.contacts_hash),
             updated_at_ms = excluded.updated_at_ms;",
    )?;
    for p in peers {
        stmt.execute(params![
            ns.as_str(),
            peer_kind_to_str(p.kind),
            p.id,
            p.access_hash,
            p.bot.map(i64::from),
            p.is_self.map(i64::from),
            p.username,
            p.title,
            p.phone,
            p.contacts_hash,
            now_ms,
        ])
        .and_then(require_one_row)?;
    }
    Ok(())
}

pub(crate) fn upsert_peers_tx(
    conn: &mut Connection,
    ns: &Namespace,
    owner: Option<i64>,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        if let Some(owner) = owner {
            if query_namespace(tx, ns.as_str())?.and_then(|rec| rec.user_id) != Some(owner) {
                return Ok(());
            }
        } else {
            ensure_namespace_in_tx(tx, ns, "builtin", None, 2, now_ms)?;
        }
        upsert_peers_in_tx(tx, ns, peers, now_ms)
    })
}

fn save_dc_endpoints_in_tx(
    tx: &Connection,
    ns: &Namespace,
    endpoints: &[DcEndpointRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    {
        let mut del = tx.prepare_cached("DELETE FROM dc_endpoints WHERE namespace = ?1;")?;
        del.execute(params![ns.as_str()])?;
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO dc_endpoints (
             namespace, dc_id, ipv4, ipv6, media_only_addr, cdn_addr, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
    )?;
    for ep in endpoints {
        stmt.execute(params![
            ns.as_str(),
            ep.dc_id,
            ep.ipv4,
            ep.ipv6,
            ep.media_only_addr,
            ep.cdn_addr,
            now_ms,
        ])
        .and_then(require_one_row)?;
    }
    Ok(())
}

pub(crate) fn save_dc_endpoints_tx(
    conn: &mut Connection,
    ns: &Namespace,
    endpoints: &[DcEndpointRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        ensure_namespace_in_tx(tx, ns, "builtin", None, 2, now_ms)?;
        save_dc_endpoints_in_tx(tx, ns, endpoints, now_ms)
    })
}

fn save_updates_state_in_tx(
    tx: &Connection,
    ns: &Namespace,
    state: &SnapshotUpdatesState,
    now_ms: i64,
) -> Result<(), StorageError> {
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO updates_state (namespace, pts, qts, date, seq, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(namespace) DO UPDATE SET
                 pts = excluded.pts,
                 qts = excluded.qts,
                 date = excluded.date,
                 seq = excluded.seq,
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        stmt.execute(params![
            ns.as_str(),
            state.pts,
            state.qts,
            state.date,
            state.seq,
            now_ms
        ])
        .and_then(require_one_row)?;
    }
    {
        let mut del =
            tx.prepare_cached("DELETE FROM channel_updates_state WHERE namespace = ?1;")?;
        del.execute(params![ns.as_str()])?;
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO channel_updates_state (namespace, channel_id, pts, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4);",
    )?;
    for ch in &state.channels {
        stmt.execute(params![ns.as_str(), ch.id, ch.pts, now_ms])
            .and_then(require_one_row)?;
    }
    Ok(())
}

pub(crate) fn save_app_metadata_tx(
    conn: &mut Connection,
    entries: &[(String, String)],
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        let mut stmt = tx.prepare_cached(super::APP_METADATA_UPSERT_SQL)?;
        for (key, value_json) in entries {
            stmt.execute(params![key, value_json, now_ms])
                .and_then(require_one_row)?;
        }
        Ok(())
    })
}

pub(super) fn upsert_app_metadata_in_tx(
    tx: &Connection,
    key: &str,
    value: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    tx.prepare_cached(super::APP_METADATA_UPSERT_SQL)?
        .execute(params![key, value, now_ms])
        .and_then(require_one_row)
}

/// Removes the `app_metadata` entry under `key`; a missing entry is not an error.
pub(crate) fn delete_app_metadata_tx(conn: &Connection, key: &str) -> Result<(), StorageError> {
    conn.prepare_cached("DELETE FROM app_metadata WHERE key = ?1;")?
        .execute(params![key])?;
    Ok(())
}

fn save_session_in_tx(
    tx: &Connection,
    session: PreparedSession,
) -> Result<SessionRevision, StorageError> {
    let mut record = session.record;
    let ns = &record.namespace;
    let now_ms = record.updated_at_ms;
    let mut purge_peers = record.secret_ref.is_none();
    let mut purge_transfers = false;
    let mut purge_upload_state = false;
    if let Some(prev) = query_namespace(tx, ns.as_str())? {
        session.mode.check_occupied(ns, prev.user_id.is_some())?;
        record.created_at_ms = prev.created_at_ms;
        let user_changed = record.user_id.is_some() && prev.user_id != record.user_id;
        let switched_account = prev.user_id.is_some() && user_changed;
        let same_owner = prev.user_id.is_some() && prev.user_id == record.user_id;
        let preserved = session.prior_keys == PriorAuthKeys::Preserved;
        let keys_changed = session.prior_keys == PriorAuthKeys::Replaced
            || (prev.secret_ref.is_some() && !preserved);
        let unverified = record.user_id.is_none() && !preserved;
        let replace_profile =
            session.mode != SessionWrite::Refresh || (keys_changed && !same_owner) || unverified;

        // Only a continuous refresh can inherit the old profile and peer cache.
        purge_peers = replace_profile || user_changed;
        if !purge_peers {
            record.user_id = prev.user_id;
            record.username = prev.username;
            record.first_name = prev.first_name;
            record.last_name = prev.last_name;
            record.is_bot = prev.is_bot;
        }

        // Key rotation invalidates unfinished uploads. A new or unverified
        // owner must also lose the prior account's tasks and delivery receipts.
        purge_transfers = switched_account || (replace_profile && !same_owner);
        purge_upload_state = replace_profile || keys_changed;
    }

    upsert_namespace_profile_in_tx(tx, &record)?;
    // Return the exact revision committed by this writer, without a fallible
    // second read after the transaction has already succeeded.
    let revision = format!("\"{}\"", TransferId::new());
    upsert_app_metadata_in_tx(tx, &revision_key(ns), &revision, now_ms)?;
    save_dc_endpoints_in_tx(tx, ns, &session.dc_endpoints, now_ms)?;
    if let Some(state) = session.updates_state {
        save_updates_state_in_tx(tx, ns, &state, now_ms)?;
    } else {
        delete_updates_state_in_tx(tx, ns)?;
    }
    if purge_peers {
        delete_peers_in_tx(tx, ns)?;
    }
    if purge_transfers {
        delete_namespace_transfers_in_tx(tx, ns)?;
    } else if purge_upload_state {
        delete_namespace_upload_state_in_tx(tx, ns)?;
    }
    upsert_peers_in_tx(tx, ns, &session.peers, now_ms)?;
    Ok(SessionRevision {
        namespace: record.namespace,
        value: Some(revision),
    })
}

pub(crate) fn save_session_split_tx(
    conn: &mut Connection,
    session: PreparedSession,
) -> Result<SessionRevision, StorageError> {
    with_immediate_tx(conn, |tx| save_session_in_tx(tx, session))
}

pub(crate) fn import_prepared_tx(
    conn: &mut Connection,
    items: Vec<PreparedSession>,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        for item in items {
            save_session_in_tx(tx, item)?;
        }
        Ok(())
    })
}
