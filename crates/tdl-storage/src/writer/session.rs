use std::sync::atomic::AtomicU64;

use rusqlite::{Connection, params};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::SnapshotUpdatesState;

use super::tasks::ensure_namespace_in_tx;
use super::{
    OverlayMap, PreparedNamespaceImport, PreparedSessionMeta, SeqGuard, with_immediate_tx,
};
use crate::error::StorageError;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, peer_kind_to_str, revision_key,
};
use crate::queries::query_namespace;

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
    ])?;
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
        ])?;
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
        ])?;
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
        ])?;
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
        stmt.execute(params![ns.as_str(), ch.id, ch.pts, now_ms])?;
    }
    Ok(())
}

pub(crate) fn save_app_metadata_tx(
    conn: &mut Connection,
    entries: &[(String, String)],
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO app_metadata (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        for (key, value_json) in entries {
            stmt.execute(params![key, value_json, now_ms])?;
        }
        Ok(())
    })
}

/// Removes the `app_metadata` entry under `key`; a missing entry is not an error.
pub(crate) fn delete_app_metadata_tx(conn: &mut Connection, key: &str) -> Result<(), StorageError> {
    conn.prepare_cached("DELETE FROM app_metadata WHERE key = ?1;")?
        .execute(params![key])?;
    Ok(())
}

fn advance_revision(tx: &Connection, ns: &Namespace, now_ms: i64) -> Result<(), StorageError> {
    // Timestamps can coincide, and restoring the same user can still replace their session.
    tx.prepare_cached(
        "INSERT OR REPLACE INTO app_metadata (key, value_json, updated_at_ms)
         VALUES (?1, ?2, ?3)",
    )?
    .execute(params![
        revision_key(ns),
        format!("\"{}\"", TransferId::new()),
        now_ms
    ])?;
    Ok(())
}

fn save_session_split_in_tx(
    tx: &Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let existing = query_namespace(tx, ns.as_str())?;
    let replace_profile = session.mode != super::SessionWrite::Refresh;
    session.mode.check_occupied(
        ns,
        existing.as_ref().is_some_and(|rec| rec.user_id.is_some()),
    )?;
    let (rec, purge_stale_peers, purge_transfers, purge_upload_state) = match existing {
        Some(prev) => {
            let user_changed = session.user_id.is_some() && prev.user_id != session.user_id;
            let switched_account = prev.user_id.is_some() && user_changed;
            let unknown_or_switched_owner = prev.user_id.is_none()
                || session.user_id.is_none()
                || prev.user_id != session.user_id;
            let auth_keys_changed = session.auth_keys_replaced
                || (prev.secret_ref.is_some() && !session.preserved_prior_auth_keys);
            let unverified_anonymous_takeover =
                session.user_id.is_none() && !session.preserved_prior_auth_keys;
            let replaced_unknown_owner =
                (auth_keys_changed && unknown_or_switched_owner) || unverified_anonymous_takeover;
            let purge_idem = switched_account
                || ((replace_profile || auth_keys_changed) && unknown_or_switched_owner)
                || unverified_anonymous_takeover;
            let purge_state = purge_idem || replace_profile || auth_keys_changed;
            let (username, first_name, last_name, is_bot) = if replace_profile {
                (
                    session.username.clone(),
                    session.first_name.clone(),
                    session.last_name.clone(),
                    session.is_bot,
                )
            } else if user_changed || replaced_unknown_owner {
                (None, None, None, false)
            } else {
                (prev.username, prev.first_name, prev.last_name, prev.is_bot)
            };
            (
                NamespaceRecord {
                    namespace: ns.clone(),
                    app_kind: session.app_kind.clone(),
                    api_id: session.api_id,
                    home_dc: session.home_dc,
                    user_id: if replace_profile || replaced_unknown_owner {
                        session.user_id
                    } else {
                        session.user_id.or(prev.user_id)
                    },
                    username,
                    first_name,
                    last_name,
                    is_bot,
                    secret_ref: Some(session.secret_ref.clone()),
                    created_at_ms: prev.created_at_ms,
                    updated_at_ms: now_ms,
                },
                user_changed || replace_profile || replaced_unknown_owner,
                purge_idem,
                purge_state,
            )
        }
        None => {
            let mut rec = NamespaceRecord::new(
                ns.clone(),
                session.app_kind.clone(),
                session.api_id,
                session.home_dc,
                now_ms,
            );
            rec.user_id = session.user_id;
            rec.username = session.username.clone();
            rec.first_name = session.first_name.clone();
            rec.last_name = session.last_name.clone();
            rec.is_bot = session.is_bot;
            rec.secret_ref = Some(session.secret_ref.clone());
            (rec, false, false, false)
        }
    };

    upsert_namespace_profile_in_tx(tx, &rec)?;
    advance_revision(tx, ns, now_ms)?;
    save_dc_endpoints_in_tx(tx, ns, &session.dc_endpoints, now_ms)?;
    save_updates_state_in_tx(tx, ns, &session.updates_state, now_ms)?;
    if purge_stale_peers {
        delete_peers_in_tx(tx, ns)?;
    }
    if purge_transfers {
        delete_namespace_transfers_in_tx(tx, ns)?;
    } else if purge_upload_state {
        delete_namespace_upload_state_in_tx(tx, ns)?;
    }
    upsert_peers_in_tx(tx, ns, peers, now_ms)?;
    Ok(())
}

pub(crate) fn save_session_split_tx(
    conn: &mut Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        save_session_split_in_tx(tx, ns, session, peers, now_ms)
    })
}

pub(crate) fn import_prepared_tx(
    conn: &mut Connection,
    items: Vec<PreparedNamespaceImport>,
    now_ms: i64,
) -> Result<(), StorageError> {
    with_immediate_tx(conn, |tx| {
        for item in items {
            match item {
                PreparedNamespaceImport::WithSession {
                    namespace,
                    session,
                    peers,
                } => save_session_split_in_tx(tx, &namespace, &session, &peers, now_ms)?,
                PreparedNamespaceImport::WithoutSession {
                    mut record,
                    dc_endpoints,
                    peers,
                    updates_state,
                } => {
                    let ns = &record.namespace;
                    let existing = query_namespace(tx, ns.as_str())?;
                    record.created_at_ms = existing.as_ref().map_or(now_ms, |p| p.created_at_ms);
                    upsert_namespace_profile_in_tx(tx, &record)?;
                    advance_revision(tx, ns, now_ms)?;
                    save_dc_endpoints_in_tx(tx, ns, &dc_endpoints, now_ms)?;
                    delete_peers_in_tx(tx, ns)?;
                    if let Some(prev) = existing {
                        if prev.user_id.is_none() || prev.user_id != record.user_id {
                            delete_namespace_transfers_in_tx(tx, ns)?;
                        } else {
                            delete_namespace_upload_state_in_tx(tx, ns)?;
                        }
                    }
                    upsert_peers_in_tx(tx, ns, &peers, now_ms)?;
                    if let Some(ref state) = updates_state {
                        save_updates_state_in_tx(tx, ns, state, now_ms)?;
                    } else {
                        delete_updates_state_in_tx(tx, ns)?;
                    }
                }
            }
        }
        Ok(())
    })
}
