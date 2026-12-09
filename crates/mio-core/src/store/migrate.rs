use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, Transaction, params, params_from_iter, types::Value as SqlValue};
use tempfile::NamedTempFile;

use super::{
    APPLICATION_ID, LEGACY_SCHEMA, body_codec, flows, lifecycle, metadata, provenance,
    schema_guard,
};

const STANDARD_PASSTHROUGH_TABLES: &[&str] = &[
    "flows",
    "websocket_messages",
    "websocket_payloads",
    "websocket_connections",
    "websocket_notes",
    "websocket_originals",
    "ext_sources",
    "ext_source_chunks",
    "ext_items",
    "ext_messages",
    "ext_http_notes",
    "ext_http_highlights",
    "intruder_runs",
    "intruder_payloads",
    "intruder_results",
    "repeater_history",
    "site_map_entries",
];

const MSG_BATCH_ROWS: usize = 1024;
const MSG_BATCH_BYTES: usize = 16 * 1024 * 1024;
const PROV_BATCH_ROWS: usize = 256;
const PROV_BATCH_BYTES: usize = 16 * 1024 * 1024;
const PARALLEL_THRESHOLD_BYTES: usize = 256 * 1024;

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(1)
}

pub(in crate::store) fn migrate_v1_to_v2(path: &Path) -> Result<()> {
    // Ensure the target file itself is writable before building a staged replacement.
    OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("旧版项目文件 {} 不可写，无法自动压缩升级", path.display()))?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp_file = NamedTempFile::new_in(parent)
        .with_context(|| format!("无法在 {} 创建升级临时文件", parent.display()))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(temp_file.path(), meta.permissions());
    }

    let src = {
        let open_src = |flags: OpenFlags| -> Result<Connection> {
            let conn = Connection::open_with_flags(path, flags)
                .with_context(|| format!("无法读取旧版项目文件 {}", path.display()))?;
            conn.busy_timeout(std::time::Duration::from_millis(1000))?;
            conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=67108864;")?;
            let _: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
            Ok(conn)
        };
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        match open_src(ro_flags) {
            Ok(conn) => conn,
            Err(_) if lifecycle::sqlite_sidecar_path(path, "-wal").exists() => {
                open_src(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?
            }
            Err(err) => return Err(err),
        }
    };

    let mut dst = Connection::open_with_flags(
        temp_file.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("无法打开升级临时数据库")?;
    dst.execute_batch(
        "PRAGMA page_size=4096;
         PRAGMA journal_mode=OFF;
         PRAGMA synchronous=OFF;
         PRAGMA foreign_keys=OFF;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-32768;
         PRAGMA trusted_schema=OFF;",
    )?;
    lifecycle::create_all_schema(&dst, false)?;

    {
        let src_tx = src.unchecked_transaction()?;
        let app_id: i32 = src_tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let schema: i32 = src_tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            app_id == APPLICATION_ID && schema == LEGACY_SCHEMA,
            "项目版本在升级前已变化；未修改文件"
        );
        schema_guard::validate_for_schema(&src_tx, LEGACY_SCHEMA)?;
        let _id = metadata::project_id(&src_tx)?;
        let _ws = metadata::workspace(&src_tx)?;

        let dst_tx = dst.transaction()?;
        for &table in STANDARD_PASSTHROUGH_TABLES {
            copy_table_verbatim(&src_tx, &dst_tx, table)?;
        }
        migrate_messages(&src_tx, &dst_tx)?;
        migrate_metadata(&src_tx, &dst_tx)?;
        copy_extra_tables(&src_tx, &dst_tx)?;
        copy_sqlite_sequence(&src_tx, &dst_tx)?;
        dst_tx.commit()?;
        src_tx.commit()?;
    }

    lifecycle::create_flows_secondary_indexes(&dst)?;
    dst.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;",
    )?;
    {
        let check_tx = dst.unchecked_transaction()?;
        schema_guard::validate(&check_tx)?;
        let _id = metadata::project_id(&check_tx)?;
        let _ws = metadata::workspace(&check_tx)?;
        check_tx.commit()?;
    }
    dst.close()
        .map_err(|(_, err)| err)
        .context("关闭升级后的临时数据库失败")?;
    temp_file.as_file().sync_all()?;
    src.close()
        .map_err(|(_, err)| err)
        .context("关闭旧版项目数据库失败")?;

    temp_file
        .persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("替换升级后的项目文件 {} 失败", path.display()))?;

    for suffix in ["-wal", "-shm"] {
        let sidecar = lifecycle::sqlite_sidecar_path(path, suffix);
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("清理旧 WAL 文件 {} 失败", sidecar.display()));
            }
        }
    }

    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(())
}

fn table_columns(tx: &Transaction<'_>, table: &str) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(&format!("PRAGMA main.table_info({})", quote_ident(table)))?;
    let mut rows = stmt.query([])?;
    let mut cols = Vec::new();
    while let Some(row) = rows.next()? {
        let hidden: i64 = row.get(5).unwrap_or(0);
        let _ = hidden;
        cols.push(row.get::<_, String>(1)?);
    }
    Ok(cols)
}

fn copy_table_verbatim(
    src_tx: &Transaction<'_>,
    dst_tx: &Transaction<'_>,
    table: &str,
) -> Result<()> {
    let cols = table_columns(src_tx, table)?;
    if cols.is_empty() {
        return Ok(());
    }
    let quoted_table = quote_ident(table);
    let col_list = cols
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = (1..=cols.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut read_stmt = src_tx.prepare(&format!("SELECT {col_list} FROM main.{quoted_table}"))?;
    let mut write_stmt = dst_tx.prepare(&format!(
        "INSERT INTO main.{quoted_table}({col_list}) VALUES({placeholders})"
    ))?;
    let mut rows = read_stmt.query([])?;
    let mut vals: Vec<SqlValue> = Vec::with_capacity(cols.len());
    while let Some(row) = rows.next()? {
        vals.clear();
        for idx in 0..cols.len() {
            vals.push(SqlValue::from(row.get_ref(idx)?));
        }
        write_stmt.execute(params_from_iter(vals.iter()))?;
    }
    Ok(())
}

struct RawMessageRow {
    flow: SqlValue,
    side: SqlValue,
    head: SqlValue,
    body: SqlValue,
}

struct EncodedMessageRow {
    flow: SqlValue,
    side: SqlValue,
    head: SqlValue,
    body: SqlValue,
    codec: u8,
}

fn encode_message_row(row: RawMessageRow) -> Result<EncodedMessageRow> {
    match row.body {
        SqlValue::Blob(raw) => {
            let (codec, stored) = body_codec::encode_message_body(&raw)?;
            let body = match stored {
                std::borrow::Cow::Borrowed(_) => SqlValue::Blob(raw),
                std::borrow::Cow::Owned(compressed) => SqlValue::Blob(compressed),
            };
            Ok(EncodedMessageRow {
                flow: row.flow,
                side: row.side,
                head: row.head,
                body,
                codec,
            })
        }
        other => Ok(EncodedMessageRow {
            flow: row.flow,
            side: row.side,
            head: row.head,
            body: other,
            codec: body_codec::BODY_CODEC_RAW,
        }),
    }
}

fn flush_message_batch(
    batch: &mut Vec<RawMessageRow>,
    batch_bytes: &mut usize,
    insert_stmt: &mut rusqlite::Statement<'_>,
    workers: usize,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let items = std::mem::take(batch);
    let total_bytes = std::mem::take(batch_bytes);
    let encoded: Vec<EncodedMessageRow> = if workers > 1
        && items.len() >= 2
        && total_bytes >= PARALLEL_THRESHOLD_BYTES
    {
        let chunk_size = items.len().div_ceil(workers);
        let mut chunks: Vec<Vec<RawMessageRow>> = Vec::with_capacity(workers);
        let mut iter = items.into_iter();
        loop {
            let chunk: Vec<RawMessageRow> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }
        let results: Vec<Result<Vec<EncodedMessageRow>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for row in chunk {
                            out.push(encode_message_row(row)?);
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("message migration worker panicked"))
                .collect()
        });
        let mut merged = Vec::new();
        for res in results {
            merged.extend(res?);
        }
        merged
    } else {
        let mut out = Vec::with_capacity(items.len());
        for row in items {
            out.push(encode_message_row(row)?);
        }
        out
    };
    for row in encoded {
        insert_stmt.execute(params![row.flow, row.side, row.head, row.body, row.codec])?;
    }
    Ok(())
}

fn migrate_messages(src_tx: &Transaction<'_>, dst_tx: &Transaction<'_>) -> Result<()> {
    let mut read_stmt = src_tx.prepare("SELECT flow, side, head, body FROM main.messages")?;
    let mut insert_stmt = dst_tx.prepare(
        "INSERT INTO main.messages(flow, side, head, body, body_codec) VALUES(?1,?2,?3,?4,?5)",
    )?;
    let workers = worker_threads();
    let mut batch = Vec::with_capacity(MSG_BATCH_ROWS);
    let mut batch_bytes = 0usize;
    let mut rows = read_stmt.query([])?;
    while let Some(row) = rows.next()? {
        let flow = SqlValue::from(row.get_ref(0)?);
        let side = SqlValue::from(row.get_ref(1)?);
        let head = SqlValue::from(row.get_ref(2)?);
        let body = SqlValue::from(row.get_ref(3)?);
        if let SqlValue::Blob(bytes) = &body {
            batch_bytes = batch_bytes.saturating_add(bytes.len());
        }
        batch.push(RawMessageRow {
            flow,
            side,
            head,
            body,
        });
        if batch.len() >= MSG_BATCH_ROWS || batch_bytes >= MSG_BATCH_BYTES {
            flush_message_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers)?;
        }
    }
    flush_message_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers)?;
    Ok(())
}

struct ProvenanceJob {
    key: String,
    raw_blob: Vec<u8>,
    raw_messages: Vec<(u8, Vec<u8>, Vec<u8>)>,
}

fn compact_v1_provenance_job(job: ProvenanceJob) -> (String, Vec<u8>) {
    let compacted = (|| -> Result<Vec<u8>> {
        if job.raw_blob.starts_with(b"P\x02") || job.raw_blob.starts_with(b"P\x03") {
            return Ok(job.raw_blob.clone());
        }
        let prov = provenance::decode_legacy_provenance(&job.raw_blob)?;
        let mut req_current = None;
        let mut req_original = None;
        let mut resp_current = None;
        let mut resp_original = None;
        let need_req = !prov.request_steps.is_empty();
        let need_resp = !prov.response_steps.is_empty();
        for (side, head, body) in job.raw_messages {
            match side {
                0 if need_req => req_current = flows::request_from_parts((head, body)).ok(),
                2 if need_req => req_original = flows::request_from_parts((head, body)).ok(),
                1 if need_resp => resp_current = flows::response_from_parts((head, body)).ok(),
                3 if need_resp => resp_original = flows::response_from_parts((head, body)).ok(),
                _ => {}
            }
        }
        let refs = provenance::MessageRefs {
            req_current: req_current.as_ref(),
            req_original: req_original.as_ref(),
            resp_current: resp_current.as_ref(),
            resp_original: resp_original.as_ref(),
        };
        provenance::encode_compact_provenance(&prov, &refs)
    })();
    match compacted {
        Ok(encoded) => (job.key, encoded),
        Err(_) => (job.key, job.raw_blob),
    }
}

fn flush_provenance_batch(
    batch: &mut Vec<ProvenanceJob>,
    batch_bytes: &mut usize,
    insert_stmt: &mut rusqlite::Statement<'_>,
    workers: usize,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let jobs = std::mem::take(batch);
    let total_bytes = std::mem::take(batch_bytes);
    let compacted: Vec<(String, Vec<u8>)> = if workers > 1
        && jobs.len() >= 2
        && total_bytes >= PARALLEL_THRESHOLD_BYTES
    {
        let chunk_size = jobs.len().div_ceil(workers);
        let mut chunks: Vec<Vec<ProvenanceJob>> = Vec::with_capacity(workers);
        let mut iter = jobs.into_iter();
        loop {
            let chunk: Vec<ProvenanceJob> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }
        let results: Vec<Vec<(String, Vec<u8>)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .into_iter()
                            .map(compact_v1_provenance_job)
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("provenance migration worker panicked"))
                .collect()
        });
        let mut merged = Vec::new();
        for part in results {
            merged.extend(part);
        }
        merged
    } else {
        jobs.into_iter().map(compact_v1_provenance_job).collect()
    };
    for (key, value) in compacted {
        insert_stmt.execute(params![key, value])?;
    }
    Ok(())
}

fn migrate_metadata(src_tx: &Transaction<'_>, dst_tx: &Transaction<'_>) -> Result<()> {
    let mut read_stmt = src_tx.prepare("SELECT key, value FROM main.metadata")?;
    let mut read_msgs = src_tx.prepare(
        "SELECT side, head, body FROM main.messages
         WHERE flow=?1 AND side IN (0, 1, 2, 3) AND typeof(head)='blob' AND typeof(body)='blob'",
    )?;
    let mut insert_stmt =
        dst_tx.prepare("INSERT INTO main.metadata(key, value) VALUES(?1,?2)")?;
    let workers = worker_threads();
    let mut batch = Vec::with_capacity(PROV_BATCH_ROWS);
    let mut batch_bytes = 0usize;
    let mut rows = read_stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key_val = SqlValue::from(row.get_ref(0)?);
        let value_val = SqlValue::from(row.get_ref(1)?);
        if let (SqlValue::Text(key_str), SqlValue::Blob(raw_blob)) = (&key_val, &value_val)
            && let Some(flow_id_str) = key_str.strip_prefix(provenance::PREFIX)
        {
            let mut raw_messages = Vec::new();
            let mut msg_rows = read_msgs.query([flow_id_str])?;
            while let Some(msg_row) = msg_rows.next()? {
                let side: u8 = msg_row.get(0)?;
                let head: Vec<u8> = msg_row.get(1)?;
                let body: Vec<u8> = msg_row.get(2)?;
                batch_bytes = batch_bytes
                    .saturating_add(head.len())
                    .saturating_add(body.len());
                raw_messages.push((side, head, body));
            }
            drop(msg_rows);
            batch_bytes = batch_bytes.saturating_add(raw_blob.len());
            batch.push(ProvenanceJob {
                key: key_str.clone(),
                raw_blob: raw_blob.clone(),
                raw_messages,
            });
            if batch.len() >= PROV_BATCH_ROWS || batch_bytes >= PROV_BATCH_BYTES {
                flush_provenance_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers)?;
            }
            continue;
        }
        insert_stmt.execute(params![key_val, value_val])?;
    }
    flush_provenance_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers)?;
    Ok(())
}

fn copy_extra_tables(src_tx: &Transaction<'_>, dst_tx: &Transaction<'_>) -> Result<()> {
    let mut known: HashSet<&str> = STANDARD_PASSTHROUGH_TABLES.iter().copied().collect();
    known.insert("messages");
    known.insert("metadata");

    let mut stmt = src_tx.prepare(
        "SELECT name, sql FROM main.sqlite_master
         WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let mut extra: Vec<(String, String)> = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        if known.iter().any(|k| k.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if let Some(sql) = row.get::<_, Option<String>>(1)? {
            extra.push((name, sql));
        }
    }
    drop(rows);
    drop(stmt);

    let mut idx_stmt = src_tx.prepare(
        "SELECT sql FROM main.sqlite_master
         WHERE type='index' AND tbl_name=?1 AND sql IS NOT NULL",
    )?;
    for (name, create_sql) in extra {
        dst_tx.execute_batch(&create_sql)?;
        copy_table_verbatim(src_tx, dst_tx, &name)?;
        let mut idx_rows = idx_stmt.query([&name])?;
        while let Some(row) = idx_rows.next()? {
            let idx_sql: String = row.get(0)?;
            dst_tx.execute_batch(&idx_sql)?;
        }
    }
    Ok(())
}

fn copy_sqlite_sequence(src_tx: &Transaction<'_>, dst_tx: &Transaction<'_>) -> Result<()> {
    let exists: bool = src_tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='sqlite_sequence')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    let dst_exists: bool = dst_tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='sqlite_sequence')",
        [],
        |row| row.get(0),
    )?;
    if !dst_exists {
        return Ok(());
    }
    let mut read_stmt = src_tx.prepare("SELECT name, seq FROM main.sqlite_sequence")?;
    let mut rows = read_stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let seq: i64 = row.get(1)?;
        let updated = dst_tx.execute(
            "UPDATE main.sqlite_sequence SET seq=?2 WHERE name=?1",
            params![&name, seq],
        )?;
        if updated == 0 {
            dst_tx.execute(
                "INSERT INTO main.sqlite_sequence(name, seq) VALUES(?1, ?2)",
                params![&name, seq],
            )?;
        }
    }
    Ok(())
}
