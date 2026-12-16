use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Condvar, LazyLock, Mutex},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, Transaction, params, params_from_iter, types::Value as SqlValue};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::{
    APPLICATION_ID, LEGACY_SCHEMA, SCHEMA, body_codec, flows, lifecycle, metadata, provenance,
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
    "live_http_annotations",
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

static PROCESS_MIGRATION_LOCKS: LazyLock<(Mutex<HashSet<String>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashSet::new()), Condvar::new()));

struct InProcessMigrationKey(String);

impl Drop for InProcessMigrationKey {
    fn drop(&mut self) {
        let (mutex, condvar) = &*PROCESS_MIGRATION_LOCKS;
        let mut active = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.0);
        condvar.notify_all();
    }
}

struct MigrationLockGuard {
    file: File,
    _in_process: InProcessMigrationKey,
}

impl Drop for MigrationLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn migration_lock_key(path: &Path) -> Result<String> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let digest: [u8; 32] = Sha256::digest(canonical.as_os_str().as_encoded_bytes()).into();
    Ok(hex::encode(digest))
}

fn migration_locks_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os("MIO_PROJECT_LOCKS_DIR")
        && !override_dir.is_empty()
    {
        return Ok(PathBuf::from(override_dir).join("migrations"));
    }
    if cfg!(test) {
        return Ok(std::env::temp_dir().join(format!(
            "mio-test-migration-locks-{}",
            std::process::id()
        )));
    }
    if let Some(run_dir) = crate::fs_atomic::platform_runtime_dir() {
        return Ok(run_dir.join("migration-locks"));
    }
    #[cfg(unix)]
    {
        let euid = unsafe { libc::geteuid() };
        Ok(PathBuf::from(format!("/tmp/mio-{euid}/migration-locks")))
    }
    #[cfg(not(unix))]
    {
        Ok(std::env::temp_dir().join("mio-run").join("migration-locks"))
    }
}

fn acquire_migration_lock(path: &Path) -> Result<MigrationLockGuard> {
    let key = migration_lock_key(path)?;
    let in_process = {
        let (mutex, condvar) = &*PROCESS_MIGRATION_LOCKS;
        let mut active = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !active.insert(key.clone()) {
            active = condvar
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        InProcessMigrationKey(key.clone())
    };
    let dir = migration_locks_dir()?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .with_context(|| format!("无法创建升级锁目录 {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(
            meta.is_dir()
                && !meta.file_type().is_symlink()
                && meta.uid() == unsafe { libc::geteuid() },
            "升级锁目录无效或不属于当前用户：{}",
            dir.display()
        );
    }
    let lock_path = dir.join(format!("{key}.lock"));
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(&lock_path)
        .with_context(|| format!("无法打开升级锁文件 {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("无法获取项目升级锁 {}", path.display()))?;
    Ok(MigrationLockGuard {
        file,
        _in_process: in_process,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

fn read_file_stamp(path: &Path) -> Result<Option<FileStamp>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev_ino: {
                use std::os::unix::fs::MetadataExt as _;
                (meta.dev(), meta.ino())
            },
        })),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("无法读取文件状态 {}", path.display())),
    }
}

pub(in crate::store) fn migrate_v1_to_v2_with_cancel(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
    // Ensure the target file itself is writable before acquiring locks or building a replacement.
    OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("旧版项目文件 {} 不可写，无法自动压缩升级", path.display()))?;

    let _migration_lock = acquire_migration_lock(path)?;
    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
    let wal_path = lifecycle::sqlite_sidecar_path(path, "-wal");

    let mut opened_rw = false;
    let src = {
        let open_src = |flags: OpenFlags| -> Result<Connection> {
            let conn = Connection::open_with_flags(path, flags)
                .with_context(|| format!("无法读取旧版项目文件 {}", path.display()))?;
            conn.busy_timeout(std::time::Duration::from_millis(1000))?;
            let interrupt = cancel.clone();
            conn.progress_handler(1000, Some(move || interrupt.is_cancelled()));
            conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=67108864;")?;
            let _: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
            Ok(conn)
        };
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        match open_src(ro_flags) {
            Ok(conn) => conn,
            Err(err) if lifecycle::is_sqlite_ro_wal_recovery_error(&err) && wal_path.exists() => {
                opened_rw = true;
                open_src(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?
            }
            Err(err) => return Err(err),
        }
    };

    let (app_id_check, schema_check): (i32, i32) = (
        src.pragma_query_value(None, "application_id", |row| row.get(0))?,
        src.pragma_query_value(None, "user_version", |row| row.get(0))?,
    );
    if app_id_check == APPLICATION_ID && schema_check == SCHEMA {
        // Another concurrent opener finished migrating this project while we waited for the lock.
        return Ok(());
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp_file = NamedTempFile::new_in(parent)
        .with_context(|| format!("无法在 {} 创建升级临时文件", parent.display()))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(temp_file.path(), meta.permissions());
    }

    let before_db_stamp = read_file_stamp(path)?;
    let before_wal_stamp = read_file_stamp(&wal_path)?;

    let mut dst = Connection::open_with_flags(
        temp_file.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("无法打开升级临时数据库")?;
    let dst_interrupt = cancel.clone();
    dst.progress_handler(1000, Some(move || dst_interrupt.is_cancelled()));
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

    let custom_standard_indexes: Vec<(String, String)>;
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

        custom_standard_indexes = collect_standard_table_indexes(&src_tx)?;

        let dst_tx = dst.transaction()?;
        for &table in STANDARD_PASSTHROUGH_TABLES {
            ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
            ensure_extra_columns(&src_tx, &dst_tx, table)?;
            copy_table_verbatim(&src_tx, &dst_tx, table, cancel)?;
        }
        migrate_messages(&src_tx, &dst_tx, cancel)?;
        migrate_metadata(&src_tx, &dst_tx, cancel)?;
        copy_extra_tables(&src_tx, &dst_tx, cancel)?;
        copy_sqlite_sequence(&src_tx, &dst_tx)?;
        ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
        dst_tx.commit()?;
        src_tx.commit()?;
    }

    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
    lifecycle::create_flows_secondary_indexes(&dst)?;
    recreate_missing_indexes(&dst, &custom_standard_indexes, cancel)?;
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

    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
    // Guard against concurrent external (non-MIO) writers mutating the v1 database while
    // we built the v2 snapshot. Skip WAL stamp check if our own RW fallback triggered recovery.
    ensure!(
        read_file_stamp(path)? == before_db_stamp
            && (opened_rw || read_file_stamp(&wal_path)? == before_wal_stamp),
        "项目文件在升级期间被其他进程修改；未替换原文件"
    );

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

fn is_safe_sql_type_spec(spec: &str) -> bool {
    !spec.is_empty()
        && spec
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b' ' | b'(' | b')' | b','))
}

fn ensure_extra_columns(
    src_tx: &Transaction<'_>,
    dst_tx: &Transaction<'_>,
    table: &str,
) -> Result<()> {
    let dst_cols: HashSet<String> = table_columns(dst_tx, table)?
        .into_iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mut stmt = src_tx.prepare(&format!("PRAGMA main.table_info({})", quote_ident(table)))?;
    let mut rows = stmt.query([])?;
    let mut to_add: Vec<(String, String)> = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let col_type: String = row.get(2)?;
        if !dst_cols.contains(&name.to_ascii_lowercase()) {
            to_add.push((name, col_type));
        }
    }
    drop(rows);
    drop(stmt);
    let quoted_table = quote_ident(table);
    for (name, col_type) in to_add {
        let quoted_col = quote_ident(&name);
        let trimmed = col_type.trim();
        let sql = if is_safe_sql_type_spec(trimmed) {
            format!("ALTER TABLE main.{quoted_table} ADD COLUMN {quoted_col} {trimmed}")
        } else {
            format!("ALTER TABLE main.{quoted_table} ADD COLUMN {quoted_col}")
        };
        dst_tx.execute(&sql, [])?;
    }
    Ok(())
}

fn collect_standard_table_indexes(src_tx: &Transaction<'_>) -> Result<Vec<(String, String)>> {
    let mut standard: HashSet<&str> = STANDARD_PASSTHROUGH_TABLES.iter().copied().collect();
    standard.insert("messages");
    standard.insert("metadata");
    let mut stmt = src_tx.prepare(
        "SELECT name, tbl_name, sql FROM main.sqlite_master
         WHERE type='index' AND sql IS NOT NULL",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let tbl_name: String = row.get(1)?;
        let sql: String = row.get(2)?;
        if standard.iter().any(|t| t.eq_ignore_ascii_case(&tbl_name)) {
            out.push((name, sql));
        }
    }
    Ok(out)
}

fn recreate_missing_indexes(
    dst: &Connection,
    indexes: &[(String, String)],
    cancel: &CancellationToken,
) -> Result<()> {
    let mut check_stmt = dst.prepare(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='index' AND lower(name)=lower(?1))",
    )?;
    for (name, sql) in indexes {
        ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
        let exists: bool = check_stmt.query_row([name], |row| row.get(0))?;
        if !exists {
            dst.execute(sql, [])?;
        }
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
    cancel: &CancellationToken,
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
    let mut copied = 0usize;
    while let Some(row) = rows.next()? {
        if copied.is_multiple_of(1024) {
            ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
        }
        copied += 1;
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
    extra: Vec<SqlValue>,
}

struct EncodedMessageRow {
    flow: SqlValue,
    side: SqlValue,
    head: SqlValue,
    body: SqlValue,
    codec: u8,
    extra: Vec<SqlValue>,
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
                extra: row.extra,
            })
        }
        other => Ok(EncodedMessageRow {
            flow: row.flow,
            side: row.side,
            head: row.head,
            body: other,
            codec: body_codec::BODY_CODEC_RAW,
            extra: row.extra,
        }),
    }
}

fn flush_message_batch(
    batch: &mut Vec<RawMessageRow>,
    batch_bytes: &mut usize,
    insert_stmt: &mut rusqlite::Statement<'_>,
    workers: usize,
    cancel: &CancellationToken,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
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
                        for (i, row) in chunk.into_iter().enumerate() {
                            if i.is_multiple_of(64) {
                                ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
                            }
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
        for (i, row) in items.into_iter().enumerate() {
            if i.is_multiple_of(64) {
                ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
            }
            out.push(encode_message_row(row)?);
        }
        out
    };
    for row in encoded {
        if row.extra.is_empty() {
            insert_stmt.execute(params![row.flow, row.side, row.head, row.body, row.codec])?;
        } else {
            let mut vals = Vec::with_capacity(5 + row.extra.len());
            vals.push(row.flow);
            vals.push(row.side);
            vals.push(row.head);
            vals.push(row.body);
            vals.push(SqlValue::Integer(i64::from(row.codec)));
            vals.extend(row.extra);
            insert_stmt.execute(params_from_iter(vals.iter()))?;
        }
    }
    Ok(())
}

fn migrate_messages(
    src_tx: &Transaction<'_>,
    dst_tx: &Transaction<'_>,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure_extra_columns(src_tx, dst_tx, "messages")?;
    let extra_cols: Vec<String> = table_columns(src_tx, "messages")?
        .into_iter()
        .filter(|col| {
            !matches!(
                col.to_ascii_lowercase().as_str(),
                "flow" | "side" | "head" | "body" | "body_codec"
            )
        })
        .collect();
    let (read_sql, insert_sql) = if extra_cols.is_empty() {
        (
            "SELECT flow, side, head, body FROM main.messages".to_owned(),
            "INSERT INTO main.messages(flow, side, head, body, body_codec) VALUES(?1,?2,?3,?4,?5)"
                .to_owned(),
        )
    } else {
        let extra_quoted = extra_cols
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(",");
        let total_insert_cols = 5 + extra_cols.len();
        let placeholders = (1..=total_insert_cols)
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        (
            format!("SELECT flow, side, head, body, {extra_quoted} FROM main.messages"),
            format!(
                "INSERT INTO main.messages(flow, side, head, body, body_codec, {extra_quoted}) VALUES({placeholders})"
            ),
        )
    };
    let mut read_stmt = src_tx.prepare(&read_sql)?;
    let mut insert_stmt = dst_tx.prepare(&insert_sql)?;
    let workers = worker_threads();
    let mut batch = Vec::with_capacity(MSG_BATCH_ROWS);
    let mut batch_bytes = 0usize;
    let mut rows = read_stmt.query([])?;
    while let Some(row) = rows.next()? {
        let flow = SqlValue::from(row.get_ref(0)?);
        let side = SqlValue::from(row.get_ref(1)?);
        let head = SqlValue::from(row.get_ref(2)?);
        let body = SqlValue::from(row.get_ref(3)?);
        let mut extra = Vec::with_capacity(extra_cols.len());
        for idx in 0..extra_cols.len() {
            extra.push(SqlValue::from(row.get_ref(4 + idx)?));
        }
        if let SqlValue::Blob(bytes) = &body {
            batch_bytes = batch_bytes.saturating_add(bytes.len());
        }
        batch.push(RawMessageRow {
            flow,
            side,
            head,
            body,
            extra,
        });
        if batch.len() >= MSG_BATCH_ROWS || batch_bytes >= MSG_BATCH_BYTES {
            flush_message_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers, cancel)?;
        }
    }
    flush_message_batch(&mut batch, &mut batch_bytes, &mut insert_stmt, workers, cancel)?;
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
    cancel: &CancellationToken,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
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
        type ProvenanceChunkResult = Result<Vec<(String, Vec<u8>)>>;
        let results: Vec<ProvenanceChunkResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for (i, job) in chunk.into_iter().enumerate() {
                            if i.is_multiple_of(32) {
                                ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
                            }
                            out.push(compact_v1_provenance_job(job));
                        }
                        Ok(out)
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
            merged.extend(part?);
        }
        merged
    } else {
        let mut out = Vec::with_capacity(jobs.len());
        for (i, job) in jobs.into_iter().enumerate() {
            if i.is_multiple_of(32) {
                ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
            }
            out.push(compact_v1_provenance_job(job));
        }
        out
    };
    for (key, value) in compacted {
        insert_stmt.execute(params![key, value])?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct BackfillHistoryMetaInner {
    #[serde(default)]
    capture_number: Option<u64>,
    #[serde(default)]
    response_length: Option<u64>,
}

#[derive(Deserialize)]
struct BackfillHistoryMeta {
    revision: u64,
    metadata: BackfillHistoryMetaInner,
}

fn migrate_metadata(
    src_tx: &Transaction<'_>,
    dst_tx: &Transaction<'_>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut read_stmt = src_tx.prepare("SELECT key, value FROM main.metadata")?;
    let mut read_msgs = src_tx.prepare(
        "SELECT side, head, body FROM main.messages
         WHERE flow=?1 AND side IN (0, 1, 2, 3) AND typeof(head)='blob' AND typeof(body)='blob'",
    )?;
    let mut insert_stmt =
        dst_tx.prepare("INSERT INTO main.metadata(key, value) VALUES(?1,?2)")?;
    let mut backfill_flow_meta = dst_tx.prepare(
        "UPDATE main.flows
         SET capture_number=COALESCE(capture_number, ?1),
             response_length=COALESCE(response_length, ?2)
         WHERE id=?3 AND revision=?4 AND (capture_number IS NULL OR response_length IS NULL)",
    )?;
    let workers = worker_threads();
    let mut batch = Vec::with_capacity(PROV_BATCH_ROWS);
    let mut batch_bytes = 0usize;
    let mut rows = read_stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key_val = SqlValue::from(row.get_ref(0)?);
        let value_val = SqlValue::from(row.get_ref(1)?);
        if let (SqlValue::Text(key_str), SqlValue::Blob(raw_blob)) = (&key_val, &value_val) {
            if let Some(flow_id_str) = key_str.strip_prefix(provenance::PREFIX) {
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
                    flush_provenance_batch(
                        &mut batch,
                        &mut batch_bytes,
                        &mut insert_stmt,
                        workers,
                        cancel,
                    )?;
                }
                continue;
            }
            if let Some(flow_id_str) = key_str.strip_prefix("http_history_meta:")
                && let Ok(meta) = serde_json::from_slice::<BackfillHistoryMeta>(raw_blob)
                && let Ok(revision) = i64::try_from(meta.revision)
            {
                let cap_num = meta
                    .metadata
                    .capture_number
                    .filter(|&v| v > 0)
                    .and_then(|v| i64::try_from(v).ok());
                let resp_len = meta
                    .metadata
                    .response_length
                    .and_then(|v| i64::try_from(v).ok());
                if cap_num.is_some() || resp_len.is_some() {
                    backfill_flow_meta.execute(params![
                        cap_num,
                        resp_len,
                        flow_id_str,
                        revision,
                    ])?;
                }
            }
        }
        insert_stmt.execute(params![key_val, value_val])?;
    }
    flush_provenance_batch(
        &mut batch,
        &mut batch_bytes,
        &mut insert_stmt,
        workers,
        cancel,
    )?;
    Ok(())
}

fn copy_extra_tables(
    src_tx: &Transaction<'_>,
    dst_tx: &Transaction<'_>,
    cancel: &CancellationToken,
) -> Result<()> {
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
        ensure!(!cancel.is_cancelled(), "项目升级已取消；未修改原文件");
        dst_tx.execute_batch(&create_sql)?;
        copy_table_verbatim(src_tx, dst_tx, &name, cancel)?;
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
