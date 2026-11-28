use std::sync::atomic::AtomicU64;

use rusqlite::{Connection, OptionalExtension, params};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::SnapshotUpdatesState;

use super::tasks::ensure_namespace_in_tx;
use super::{OverlayMap, PreparedNamespaceImport, PreparedSessionMeta, SeqGuard};
use crate::error::StorageError;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, RedactedConfigSummary, peer_kind_to_str,
};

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

pub(super) fn upsert_namespace_profile_tx(
    conn: &mut Connection,
    rec: &NamespaceRecord,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    upsert_namespace_profile_in_tx(&tx, rec)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn delete_namespace_tx(
    conn: &mut Connection,
    ns: &Namespace,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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

pub(super) fn upsert_peers_tx(
    conn: &mut Connection,
    ns: &Namespace,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    upsert_peers_in_tx(&tx, ns, peers, now_ms)?;
    tx.commit()?;
    Ok(())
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

pub(super) fn save_dc_endpoints_tx(
    conn: &mut Connection,
    ns: &Namespace,
    endpoints: &[DcEndpointRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    save_dc_endpoints_in_tx(&tx, ns, endpoints, now_ms)?;
    tx.commit()?;
    Ok(())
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

pub(super) fn save_updates_state_tx(
    conn: &mut Connection,
    ns: &Namespace,
    state: &SnapshotUpdatesState,
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    save_updates_state_in_tx(&tx, ns, state, now_ms)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn save_config_audit_tx(
    conn: &mut Connection,
    ns: &Namespace,
    summary: &RedactedConfigSummary,
    now_ms: i64,
) -> Result<(), StorageError> {
    let summary_json = serde_json::to_string(summary)
        .map_err(|e| StorageError::Sqlite(format!("serialize config audit: {e}")))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO config_audit (namespace, changed_at_ms, summary_json) VALUES (?1, ?2, ?3);",
        )?;
        stmt.execute(params![ns.as_str(), now_ms, summary_json])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn save_app_metadata_tx(
    conn: &mut Connection,
    key: &str,
    value_json: &str,
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO app_metadata (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        stmt.execute(params![key, value_json, now_ms])?;
    }
    tx.commit()?;
    Ok(())
}

struct ExistingNamespaceRow {
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: i64,
    created_at_ms: i64,
}

fn save_session_split_in_tx(
    tx: &Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let existing: Option<ExistingNamespaceRow> = {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, username, first_name, last_name, is_bot, created_at_ms
             FROM namespaces WHERE namespace = ?1;",
        )?;
        stmt.query_row(params![ns.as_str()], |r| {
            Ok(ExistingNamespaceRow {
                user_id: r.get(0)?,
                username: r.get(1)?,
                first_name: r.get(2)?,
                last_name: r.get(3)?,
                is_bot: r.get(4)?,
                created_at_ms: r.get(5)?,
            })
        })
        .optional()?
    };

    let (rec, purge_stale_peers) = match existing {
        Some(prev) => {
            let user_changed = session.user_id.is_some() && prev.user_id != session.user_id;
            let (username, first_name, last_name, is_bot) = if session.overwrite_profile_fields {
                (
                    session.username.clone(),
                    session.first_name.clone(),
                    session.last_name.clone(),
                    session.is_bot,
                )
            } else if user_changed {
                (None, None, None, false)
            } else {
                (
                    prev.username,
                    prev.first_name,
                    prev.last_name,
                    prev.is_bot != 0,
                )
            };
            (
                NamespaceRecord {
                    namespace: ns.clone(),
                    app_kind: session.app_kind.clone(),
                    api_id: session.api_id,
                    home_dc: session.home_dc,
                    user_id: session.user_id.or(prev.user_id),
                    username,
                    first_name,
                    last_name,
                    is_bot,
                    secret_ref: Some(session.secret_ref.clone()),
                    created_at_ms: prev.created_at_ms,
                    updated_at_ms: now_ms,
                },
                user_changed || session.overwrite_profile_fields,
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
            (rec, false)
        }
    };

    upsert_namespace_profile_in_tx(tx, &rec)?;
    save_dc_endpoints_in_tx(tx, ns, &session.dc_endpoints, now_ms)?;
    save_updates_state_in_tx(tx, ns, &session.updates_state, now_ms)?;
    if purge_stale_peers {
        delete_peers_in_tx(tx, ns)?;
    }
    upsert_peers_in_tx(tx, ns, peers, now_ms)?;
    Ok(())
}

pub(super) fn save_session_split_tx(
    conn: &mut Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    save_session_split_in_tx(&tx, ns, session, peers, now_ms)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn import_prepared_tx(
    conn: &mut Connection,
    items: &[PreparedNamespaceImport],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for item in items {
        let ns = &item.namespace;
        if let Some(ref sess) = item.session {
            save_session_split_in_tx(&tx, ns, sess, &item.peers, now_ms)?;
        } else {
            let existing_created_at: Option<i64> = {
                let mut stmt = tx
                    .prepare_cached("SELECT created_at_ms FROM namespaces WHERE namespace = ?1;")?;
                stmt.query_row(params![ns.as_str()], |r| r.get(0))
                    .optional()?
            };
            let rec = NamespaceRecord {
                namespace: ns.clone(),
                app_kind: item.app_kind.clone(),
                api_id: item.api_id,
                home_dc: item.home_dc,
                user_id: item.user_id,
                username: item.username.clone(),
                first_name: item.first_name.clone(),
                last_name: item.last_name.clone(),
                is_bot: item.is_bot,
                secret_ref: None,
                created_at_ms: existing_created_at.unwrap_or(now_ms),
                updated_at_ms: now_ms,
            };
            upsert_namespace_profile_in_tx(&tx, &rec)?;
            save_dc_endpoints_in_tx(&tx, ns, &item.dc_endpoints, now_ms)?;
            delete_peers_in_tx(&tx, ns)?;
            upsert_peers_in_tx(&tx, ns, &item.peers, now_ms)?;
            if let Some(ref state) = item.updates_state {
                save_updates_state_in_tx(&tx, ns, state, now_ms)?;
            } else {
                delete_updates_state_in_tx(&tx, ns)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}
