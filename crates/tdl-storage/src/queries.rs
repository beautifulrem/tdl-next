use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};
use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferKind, TransferTask};
use tdl_protocol::{SnapshotChannelState, SnapshotUpdatesState};

use crate::error::StorageError;
use crate::models::{
    CachedPeerRecord, ConfigAuditEntry, DcEndpointRecord, NamespaceRecord, TransferHistoryEntry,
    i64_to_u64, peer_kind_from_str, transfer_kind_from_str, transfer_state_from_str,
};

pub(crate) fn query_namespace(
    conn: &Connection,
    ns: &str,
) -> Result<Option<NamespaceRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
         FROM namespaces WHERE namespace = ?1;",
    )?;
    let row: Option<NamespaceRawRow> = stmt
        .query_row(params![ns], row_to_namespace_raw)
        .optional()?;
    row.map(raw_to_namespace_record).transpose()
}

pub(crate) fn query_all_namespaces(
    conn: &Connection,
) -> Result<Vec<NamespaceRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
         FROM namespaces ORDER BY namespace ASC;",
    )?;
    let rows = stmt.query_map([], row_to_namespace_raw)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(raw_to_namespace_record(item?)?);
    }
    Ok(out)
}

pub(crate) fn query_tasks_by_ids(
    conn: &Connection,
    id_strings: &[String],
) -> Result<HashMap<TransferId, TransferTask>, StorageError> {
    let mut map = HashMap::with_capacity(id_strings.len());
    for chunk in id_strings.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                    t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                    t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                    b.compact_ranges
             FROM tasks t
             LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
             WHERE t.id IN ({placeholders});"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt.query(params_refs.as_slice())?;
        while let Some(row) = rows.next()? {
            let raw = row_to_raw_task(row)?;
            let task = raw_task_to_domain(raw)?;
            map.insert(task.id, task);
        }
    }
    Ok(map)
}

pub(crate) fn query_list_tasks(
    conn: &Connection,
    ns_q: Option<&str>,
    st_q: Option<&str>,
) -> Result<Vec<TransferTask>, StorageError> {
    const SQL_ALL: &str = "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                b.compact_ranges
         FROM tasks t
         LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
         ORDER BY t.created_at_ms ASC, t.id ASC;";
    const SQL_BY_NS: &str = "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                b.compact_ranges
         FROM tasks t
         LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
         WHERE t.namespace = ?1
         ORDER BY t.created_at_ms ASC, t.id ASC;";
    const SQL_BY_STATE: &str =
        "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                b.compact_ranges
         FROM tasks t
         LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
         WHERE t.state = ?1
         ORDER BY t.created_at_ms ASC, t.id ASC;";
    const SQL_BY_NS_STATE: &str =
        "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                b.compact_ranges
         FROM tasks t
         LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
         WHERE t.namespace = ?1 AND t.state = ?2
         ORDER BY t.created_at_ms ASC, t.id ASC;";

    let sql = match (ns_q, st_q) {
        (None, None) => SQL_ALL,
        (Some(_), None) => SQL_BY_NS,
        (None, Some(_)) => SQL_BY_STATE,
        (Some(_), Some(_)) => SQL_BY_NS_STATE,
    };
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = match (ns_q, st_q) {
        (None, None) => stmt.query([])?,
        (Some(ns), None) => stmt.query(params![ns])?,
        (None, Some(st)) => stmt.query(params![st])?,
        (Some(ns), Some(st)) => stmt.query(params![ns, st])?,
    };
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let raw = row_to_raw_task(row)?;
        out.push(raw_task_to_domain(raw)?);
    }
    Ok(out)
}

pub(crate) fn query_transfer_history(
    conn: &Connection,
    ns: &str,
    limit: i64,
) -> Result<Vec<TransferHistoryEntry>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, task_id, namespace, kind, final_state, destination,
                total_bytes, duration_ms, completed_at_ms, error_summary
         FROM transfer_history
         WHERE namespace = ?1
         ORDER BY completed_at_ms DESC, id DESC
         LIMIT ?2;",
    )?;
    let rows = stmt.query_map(params![ns, limit], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let r = item?;
        let final_state = transfer_state_from_str(&r.4)?;
        let kind: TransferKind = transfer_kind_from_str(&r.3)?;
        out.push(TransferHistoryEntry {
            id: r.0,
            task_id: r.1.parse()?,
            namespace: Namespace::new(&r.2)?,
            kind,
            final_state,
            destination: r.5.map(PathBuf::from),
            total_bytes: i64_to_u64(r.6, "total_bytes")?,
            duration_ms: r.7,
            completed_at_ms: r.8,
            error_summary: r.9,
        });
    }
    Ok(out)
}

pub(crate) fn query_peers(
    conn: &Connection,
    ns: &str,
) -> Result<Vec<CachedPeerRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT peer_kind, peer_id, access_hash, bot, is_self,
                username, title, phone, contacts_hash
         FROM peer_cache WHERE namespace = ?1
         ORDER BY peer_kind ASC, peer_id ASC;",
    )?;
    let rows = stmt.query_map(params![ns], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<i64>>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let r = item?;
        out.push(CachedPeerRecord {
            kind: peer_kind_from_str(&r.0)?,
            id: r.1,
            access_hash: r.2,
            bot: r.3.map(|v| v != 0),
            is_self: r.4.map(|v| v != 0),
            username: r.5,
            title: r.6,
            phone: r.7,
            contacts_hash: r.8,
        });
    }
    Ok(out)
}

pub(crate) fn query_dc_endpoints(
    conn: &Connection,
    ns: &str,
) -> Result<Vec<DcEndpointRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT dc_id, ipv4, ipv6, media_only_addr, cdn_addr
         FROM dc_endpoints WHERE namespace = ?1 ORDER BY dc_id ASC;",
    )?;
    let rows = stmt.query_map(params![ns], |r| {
        Ok(DcEndpointRecord {
            dc_id: r.get(0)?,
            ipv4: r.get(1)?,
            ipv6: r.get(2)?,
            media_only_addr: r.get(3)?,
            cdn_addr: r.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

pub(crate) fn query_updates_state(
    conn: &Connection,
    ns: &str,
) -> Result<Option<SnapshotUpdatesState>, StorageError> {
    let base: Option<(i32, i32, i32, i32)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT pts, qts, date, seq FROM updates_state WHERE namespace = ?1;",
        )?;
        stmt.query_row(params![ns], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?
    };
    let mut stmt = conn.prepare_cached(
        "SELECT channel_id, pts FROM channel_updates_state WHERE namespace = ?1 ORDER BY channel_id ASC;",
    )?;
    let ch_rows = stmt.query_map(params![ns], |r| {
        Ok(SnapshotChannelState {
            id: r.get(0)?,
            pts: r.get(1)?,
        })
    })?;
    let mut channels = Vec::new();
    for item in ch_rows {
        channels.push(item?);
    }
    if let Some((pts, qts, date, seq)) = base {
        Ok(Some(SnapshotUpdatesState {
            pts,
            qts,
            date,
            seq,
            channels,
        }))
    } else if !channels.is_empty() {
        Ok(Some(SnapshotUpdatesState {
            channels,
            ..SnapshotUpdatesState::default()
        }))
    } else {
        Ok(None)
    }
}

pub(crate) fn query_config_audits(
    conn: &Connection,
    ns: &str,
    limit: i64,
) -> Result<Vec<ConfigAuditEntry>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, namespace, changed_at_ms, summary_json
         FROM config_audit WHERE namespace = ?1
         ORDER BY changed_at_ms DESC, id DESC LIMIT ?2;",
    )?;
    let rows = stmt.query_map(params![ns, limit], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let r = item?;
        out.push(ConfigAuditEntry {
            id: r.0,
            namespace: Namespace::new(&r.1)?,
            changed_at_ms: r.2,
            summary_json: r.3,
        });
    }
    Ok(out)
}

pub(crate) fn query_app_metadata(
    conn: &Connection,
    key: &str,
) -> Result<Option<String>, StorageError> {
    let mut stmt = conn.prepare_cached("SELECT value_json FROM app_metadata WHERE key = ?1;")?;
    Ok(stmt.query_row(params![key], |r| r.get(0)).optional()?)
}

pub(crate) fn query_journal_mode(conn: &Connection) -> Result<String, StorageError> {
    let mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
    Ok(mode)
}

pub(crate) fn query_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    let v: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    Ok(v)
}

pub(crate) fn load_bitmap_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
    let row: Option<(i64, Vec<u8>, Option<i64>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT total_size, compact_ranges, part_header_crc32 FROM chunk_bitmaps WHERE task_id = ?1;",
        )?;
        stmt.query_row(params![task_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?
    };
    let Some((total_i64, compact, crc_opt)) = row else {
        return Ok(None);
    };
    let total_size = i64_to_u64(total_i64, "total_size")?;
    let bm = ChunkBitmap::from_compact_bytes(total_size, &compact)?;
    let crc = crc_opt
        .map(|v| {
            u32::try_from(v).map_err(|_| {
                StorageError::DatabaseCorrupted(format!("invalid part_header_crc32 {v}"))
            })
        })
        .transpose()?;
    Ok(Some((bm, crc)))
}

pub(crate) fn load_task_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<TransferTask>, StorageError> {
    let row: Option<TaskRawRow> = {
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json, t.source_link_json,
                    t.destination, t.staging_path, t.created_at_ms, t.updated_at_ms,
                    t.rate_limit_until_ms, t.attempt, t.last_error,
                    b.compact_ranges
             FROM tasks t
             LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
             WHERE t.id = ?1;",
        )?;
        stmt.query_row(params![task_id.to_string()], row_to_raw_task)
            .optional()?
    };
    row.map(raw_task_to_domain).transpose()
}

pub(crate) struct TaskRawRow {
    pub id: String,
    pub namespace: String,
    pub kind: String,
    pub state: String,
    pub total_size: i64,
    pub media_json: Option<String>,
    pub source_link_json: Option<String>,
    pub destination: Option<String>,
    pub staging_path: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub rate_limit_until_ms: Option<i64>,
    pub attempt: i64,
    pub last_error: Option<String>,
    pub compact_ranges: Option<Vec<u8>>,
}

pub(crate) fn row_to_raw_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRawRow> {
    Ok(TaskRawRow {
        id: r.get(0)?,
        namespace: r.get(1)?,
        kind: r.get(2)?,
        state: r.get(3)?,
        total_size: r.get(4)?,
        media_json: r.get(5)?,
        source_link_json: r.get(6)?,
        destination: r.get(7)?,
        staging_path: r.get(8)?,
        created_at_ms: r.get(9)?,
        updated_at_ms: r.get(10)?,
        rate_limit_until_ms: r.get(11)?,
        attempt: r.get(12)?,
        last_error: r.get(13)?,
        compact_ranges: r.get(14)?,
    })
}

pub(crate) fn raw_task_to_domain(raw: TaskRawRow) -> Result<TransferTask, StorageError> {
    let id: TransferId = raw.id.parse()?;
    let namespace = Namespace::new(&raw.namespace)?;
    let kind = transfer_kind_from_str(&raw.kind)?;
    let state = transfer_state_from_str(&raw.state)?;
    let total_size = i64_to_u64(raw.total_size, "total_size")?;
    let bitmap = match raw.compact_ranges {
        Some(bytes) => ChunkBitmap::from_compact_bytes(total_size, &bytes)?,
        None => ChunkBitmap::new(total_size),
    };
    let media = raw
        .media_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| StorageError::DatabaseCorrupted(format!("corrupt media_json: {e}")))?;
    let source_link = raw
        .source_link_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| StorageError::DatabaseCorrupted(format!("corrupt source_link_json: {e}")))?;
    let attempt = u32::try_from(raw.attempt)
        .map_err(|_| StorageError::DatabaseCorrupted(format!("invalid attempt {}", raw.attempt)))?;

    Ok(TransferTask {
        id,
        namespace,
        kind,
        state,
        media,
        source_link,
        destination: raw.destination.map(PathBuf::from),
        staging_path: raw.staging_path.map(PathBuf::from),
        bitmap,
        created_at_ms: raw.created_at_ms,
        updated_at_ms: raw.updated_at_ms,
        rate_limit_until_ms: raw.rate_limit_until_ms,
        attempt,
        last_error: raw.last_error,
    })
}

struct NamespaceRawRow {
    namespace: String,
    app_kind: String,
    api_id: Option<i32>,
    home_dc: i32,
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: i64,
    secret_ref: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn row_to_namespace_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<NamespaceRawRow> {
    Ok(NamespaceRawRow {
        namespace: r.get(0)?,
        app_kind: r.get(1)?,
        api_id: r.get(2)?,
        home_dc: r.get(3)?,
        user_id: r.get(4)?,
        username: r.get(5)?,
        first_name: r.get(6)?,
        last_name: r.get(7)?,
        is_bot: r.get(8)?,
        secret_ref: r.get(9)?,
        created_at_ms: r.get(10)?,
        updated_at_ms: r.get(11)?,
    })
}

fn raw_to_namespace_record(r: NamespaceRawRow) -> Result<NamespaceRecord, StorageError> {
    Ok(NamespaceRecord {
        namespace: Namespace::new(&r.namespace)?,
        app_kind: r.app_kind,
        api_id: r.api_id,
        home_dc: r.home_dc,
        user_id: r.user_id,
        username: r.username,
        first_name: r.first_name,
        last_name: r.last_name,
        is_bot: r.is_bot != 0,
        secret_ref: r.secret_ref,
        created_at_ms: r.created_at_ms,
        updated_at_ms: r.updated_at_ms,
    })
}
