use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Params, Row, params, params_from_iter};
use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferTask};
use tdl_protocol::{SnapshotChannelState, SnapshotUpdatesState};

use crate::error::StorageError;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, TransferHistoryEntry, i64_to_u64,
    peer_kind_from_str, transfer_kind_from_str, transfer_state_from_str,
};
use crate::path_codec::decode_path;

fn collect_rows<T>(
    stmt: &mut rusqlite::Statement<'_>,
    params: impl Params,
    mut parse: impl FnMut(&Row<'_>) -> Result<T, StorageError>,
) -> Result<Vec<T>, StorageError> {
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(parse(row)?);
    }
    Ok(out)
}

fn query_opt_row<T>(
    stmt: &mut rusqlite::Statement<'_>,
    params: impl Params,
    parse: impl FnOnce(&Row<'_>) -> Result<T, StorageError>,
) -> Result<Option<T>, StorageError> {
    let mut rows = stmt.query(params)?;
    rows.next()?.map(parse).transpose()
}

pub(crate) fn query_namespace(
    conn: &Connection,
    ns: &str,
) -> Result<Option<NamespaceRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
         FROM namespaces WHERE namespace = ?1;",
    )?;
    query_opt_row(&mut stmt, params![ns], parse_namespace_row)
}

pub(crate) fn query_all_namespaces(
    conn: &Connection,
) -> Result<Vec<NamespaceRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
         FROM namespaces ORDER BY namespace ASC;",
    )?;
    collect_rows(&mut stmt, [], parse_namespace_row)
}

/// Canonical task-row SELECT prefix: all task columns plus the chunk-bitmap ranges,
/// shared by every task query so the column list can never drift between them.
macro_rules! task_select {
    ($($extra:literal)?) => {
        concat!(
            "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json, t.destination, t.staging_path, t.created_at_ms, t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error, b.compact_ranges",
            $($extra,)?
            " FROM tasks t LEFT JOIN chunk_bitmaps b ON b.task_id = t.id"
        )
    };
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
        let sql = format!("{} WHERE t.id IN ({placeholders});", task_select!());
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk))?;
        while let Some(row) = rows.next()? {
            let task = parse_task_row(row)?;
            map.insert(task.id, task);
        }
    }
    Ok(map)
}

#[derive(Clone, Copy)]
pub(crate) enum TaskFilter {
    All,
    State(&'static str),
    Unfinished,
}

const SQL_UNFINISHED: &str = concat!(
    task_select!(", b.total_size, b.part_header_crc32"),
    " WHERE t.state NOT IN ('completed', 'canceled') ORDER BY t.created_at_ms ASC, t.id ASC;"
);

/// Read the bitmap and its header checksum from the same SQLite snapshot.
pub(crate) fn query_recovery_tasks(
    conn: &Connection,
) -> Result<Vec<(TransferTask, Option<u32>)>, StorageError> {
    let mut stmt = conn.prepare_cached(SQL_UNFINISHED)?;
    collect_rows(&mut stmt, [], |row| {
        let task = parse_task_row(row)?;
        if let Some(size) = row.get::<_, Option<i64>>(14)?
            && i64_to_u64(size, "chunk_bitmaps.total_size")? != task.bitmap.total_size()
        {
            return Err(StorageError::DatabaseCorrupted(format!(
                "bitmap size differs from task {}",
                task.id
            )));
        }
        Ok((task, header_crc(row, 15)?))
    })
}

pub(crate) fn query_list_tasks(
    conn: &Connection,
    ns_q: Option<&str>,
    filter: TaskFilter,
) -> Result<Vec<TransferTask>, StorageError> {
    const SQL_ALL: &str = concat!(task_select!(), " ORDER BY t.created_at_ms ASC, t.id ASC;");
    const SQL_BY_NS: &str = concat!(
        task_select!(),
        " WHERE t.namespace = ?1 ORDER BY t.created_at_ms ASC, t.id ASC;"
    );
    const SQL_BY_STATE: &str = concat!(
        task_select!(),
        " WHERE t.state = ?1 ORDER BY t.created_at_ms ASC, t.id ASC;"
    );
    const SQL_BY_NS_STATE: &str = concat!(
        task_select!(),
        " WHERE t.namespace = ?1 AND t.state = ?2 ORDER BY t.created_at_ms ASC, t.id ASC;"
    );

    const SQL_NS_UNFINISHED: &str = concat!(
        task_select!(),
        " WHERE t.namespace = ?1 AND t.state NOT IN ('completed', 'canceled') ORDER BY t.created_at_ms ASC, t.id ASC;"
    );
    let sql = match (ns_q, filter) {
        (None, TaskFilter::All) => SQL_ALL,
        (Some(_), TaskFilter::All) => SQL_BY_NS,
        (None, TaskFilter::State(_)) => SQL_BY_STATE,
        (Some(_), TaskFilter::State(_)) => SQL_BY_NS_STATE,
        (None, TaskFilter::Unfinished) => SQL_UNFINISHED,
        (Some(_), TaskFilter::Unfinished) => SQL_NS_UNFINISHED,
    };
    let mut stmt = conn.prepare_cached(sql)?;
    match (ns_q, filter) {
        (None, TaskFilter::State(st)) => collect_rows(&mut stmt, params![st], parse_task_row),
        (Some(ns), TaskFilter::State(st)) => {
            collect_rows(&mut stmt, params![ns, st], parse_task_row)
        }
        (None, _) => collect_rows(&mut stmt, [], parse_task_row),
        (Some(ns), _) => collect_rows(&mut stmt, params![ns], parse_task_row),
    }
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
    collect_rows(&mut stmt, params![ns, limit], |r| {
        Ok(TransferHistoryEntry {
            id: r.get(0)?,
            task_id: r
                .get::<_, String>(1)?
                .parse()
                .map_err(|e| corrupt_field("transfer_history.task_id", e))?,
            namespace: Namespace::new(&r.get::<_, String>(2)?)
                .map_err(|e| corrupt_field("transfer_history.namespace", e))?,
            kind: transfer_kind_from_str(&r.get::<_, String>(3)?)?,
            final_state: transfer_state_from_str(&r.get::<_, String>(4)?)?,
            destination: r
                .get::<_, Option<String>>(5)?
                .map(|value| decode_path(&value))
                .transpose()?,
            total_bytes: i64_to_u64(r.get(6)?, "total_bytes")?,
            duration_ms: r.get(7)?,
            completed_at_ms: r.get(8)?,
            error_summary: r.get(9)?,
        })
    })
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
    collect_rows(&mut stmt, params![ns], |r| {
        Ok(CachedPeerRecord {
            kind: peer_kind_from_str(&r.get::<_, String>(0)?)?,
            id: r.get(1)?,
            access_hash: r.get(2)?,
            bot: r.get::<_, Option<i64>>(3)?.map(|v| v != 0),
            is_self: r.get::<_, Option<i64>>(4)?.map(|v| v != 0),
            username: r.get(5)?,
            title: r.get(6)?,
            phone: r.get(7)?,
            contacts_hash: r.get(8)?,
        })
    })
}

pub(crate) fn query_dc_endpoints(
    conn: &Connection,
    ns: &str,
) -> Result<Vec<DcEndpointRecord>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT dc_id, ipv4, ipv6, media_only_addr, cdn_addr
         FROM dc_endpoints WHERE namespace = ?1 ORDER BY dc_id ASC;",
    )?;
    collect_rows(&mut stmt, params![ns], |r| {
        Ok(DcEndpointRecord {
            dc_id: r.get(0)?,
            ipv4: r.get(1)?,
            ipv6: r.get(2)?,
            media_only_addr: r.get(3)?,
            cdn_addr: r.get(4)?,
        })
    })
}

pub(crate) fn query_updates_state(
    conn: &Connection,
    ns: &str,
) -> Result<Option<SnapshotUpdatesState>, StorageError> {
    let base: Option<(i32, i32, i32, i32)> = conn
        .prepare_cached("SELECT pts, qts, date, seq FROM updates_state WHERE namespace = ?1;")?
        .query_row(params![ns], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let mut stmt = conn.prepare_cached(
        "SELECT channel_id, pts FROM channel_updates_state WHERE namespace = ?1 ORDER BY channel_id ASC;",
    )?;
    let channels = collect_rows(&mut stmt, params![ns], |r| {
        Ok(SnapshotChannelState {
            id: r.get(0)?,
            pts: r.get(1)?,
        })
    })?;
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

pub(crate) fn query_session_revision(
    conn: &Connection,
    namespace: &Namespace,
) -> Result<crate::SessionRevision, StorageError> {
    let mut value = query_app_metadata(conn, &crate::models::revision_key(namespace))?;
    // Older databases lack revision markers. Distinguish a loaded legacy account
    // from a namespace that has since been purged.
    if value.is_none()
        && let Some(user) = query_namespace(conn, namespace.as_str())?.and_then(|r| r.user_id)
    {
        value = Some(format!("legacy:{user}"));
    }
    Ok(crate::SessionRevision {
        namespace: namespace.clone(),
        value,
    })
}

pub(crate) fn query_app_metadata(
    conn: &Connection,
    key: &str,
) -> Result<Option<String>, StorageError> {
    let mut stmt = conn.prepare_cached("SELECT value_json FROM app_metadata WHERE key = ?1;")?;
    Ok(stmt.query_row(params![key], |r| r.get(0)).optional()?)
}

pub(crate) fn query_app_metadata_prefix(
    conn: &Connection,
    prefix: &str,
) -> Result<Vec<(String, String)>, StorageError> {
    // BINARY order puts all keys with the same prefix together, including embedded NULs.
    let mut stmt = conn
        .prepare_cached("SELECT key, value_json FROM app_metadata WHERE key >= ?1 ORDER BY key;")?;
    let mut rows = stmt.query([prefix])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        if !key.starts_with(prefix) {
            break;
        }
        entries.push((key, row.get(1)?));
    }
    Ok(entries)
}

pub(crate) fn query_journal_mode(conn: &Connection) -> Result<String, StorageError> {
    Ok(conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?)
}

pub(crate) fn query_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    Ok(conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?)
}

pub(crate) fn load_bitmap_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT total_size, compact_ranges, part_header_crc32 FROM chunk_bitmaps WHERE task_id = ?1;",
    )?;
    query_opt_row(&mut stmt, params![task_id.to_string()], |r| {
        let total_size = i64_to_u64(r.get(0)?, "total_size")?;
        let compact: Vec<u8> = r.get(1)?;
        let bm = ChunkBitmap::from_compact_bytes(total_size, &compact)
            .map_err(|e| corrupt_field("chunk_bitmaps.compact_ranges", e))?;
        Ok((bm, header_crc(r, 2)?))
    })
}

fn header_crc(row: &Row<'_>, column: usize) -> Result<Option<u32>, StorageError> {
    row.get::<_, Option<i64>>(column)?
        .map(|v| {
            u32::try_from(v).map_err(|_| {
                StorageError::DatabaseCorrupted(format!("invalid part_header_crc32 {v}"))
            })
        })
        .transpose()
}

pub(crate) fn load_task_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<TransferTask>, StorageError> {
    let mut stmt = conn.prepare_cached(concat!(task_select!(), " WHERE t.id = ?1;"))?;
    query_opt_row(&mut stmt, params![task_id.to_string()], parse_task_row)
}

pub(crate) fn recovery_task_matches(
    conn: &Connection,
    task: &TransferTask,
    crc: Option<u32>,
) -> Result<bool, StorageError> {
    // The checksum isn't part of TransferTask. IS also matches an absent checksum.
    let mut stmt = conn.prepare_cached(concat!(
        task_select!(),
        " WHERE t.id = ?1 AND b.part_header_crc32 IS ?2
          AND (b.total_size IS NULL OR b.total_size = t.total_size);"
    ))?;
    let current = query_opt_row(&mut stmt, params![task.id.to_string(), crc], parse_task_row)?;
    Ok(current.as_ref() == Some(task))
}

fn corrupt_field(field: &str, err: impl std::fmt::Display) -> StorageError {
    StorageError::DatabaseCorrupted(format!("corrupt {field}: {err}"))
}

fn parse_task_row(r: &Row<'_>) -> Result<TransferTask, StorageError> {
    let total_size = i64_to_u64(r.get(4)?, "total_size")?;
    let bitmap = match r.get::<_, Option<Vec<u8>>>(13)? {
        Some(bytes) => ChunkBitmap::from_compact_bytes(total_size, &bytes)
            .map_err(|e| corrupt_field("chunk_bitmaps.compact_ranges", e))?,
        None => ChunkBitmap::new(total_size),
    };
    let media = r
        .get::<_, Option<String>>(5)?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| corrupt_field("media_json", e))?;
    let attempt_raw: i64 = r.get(11)?;
    let attempt = u32::try_from(attempt_raw)
        .map_err(|_| StorageError::DatabaseCorrupted(format!("invalid attempt {attempt_raw}")))?;

    Ok(TransferTask {
        id: r
            .get::<_, String>(0)?
            .parse()
            .map_err(|e| corrupt_field("tasks.id", e))?,
        namespace: Namespace::new(&r.get::<_, String>(1)?)
            .map_err(|e| corrupt_field("tasks.namespace", e))?,
        kind: transfer_kind_from_str(&r.get::<_, String>(2)?)?,
        state: transfer_state_from_str(&r.get::<_, String>(3)?)?,
        media,
        destination: r
            .get::<_, Option<String>>(6)?
            .map(|value| decode_path(&value))
            .transpose()?,
        staging_path: r
            .get::<_, Option<String>>(7)?
            .map(|value| decode_path(&value))
            .transpose()?,
        bitmap,
        created_at_ms: r.get(8)?,
        updated_at_ms: r.get(9)?,
        rate_limit_until_ms: r.get(10)?,
        attempt,
        last_error: r.get(12)?,
    })
}

fn parse_namespace_row(r: &Row<'_>) -> Result<NamespaceRecord, StorageError> {
    Ok(NamespaceRecord {
        namespace: Namespace::new(&r.get::<_, String>(0)?)
            .map_err(|e| corrupt_field("namespaces.namespace", e))?,
        app_kind: r.get(1)?,
        api_id: r.get(2)?,
        home_dc: r.get(3)?,
        user_id: r.get(4)?,
        username: r.get(5)?,
        first_name: r.get(6)?,
        last_name: r.get(7)?,
        is_bot: r.get::<_, i64>(8)? != 0,
        secret_ref: r.get(9)?,
        created_at_ms: r.get(10)?,
        updated_at_ms: r.get(11)?,
    })
}
