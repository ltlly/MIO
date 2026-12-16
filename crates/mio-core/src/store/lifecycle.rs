use super::*;

pub(super) const STORE_BUSY_TIMEOUT: Duration = Duration::from_millis(1000);
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
const PERIODIC_CHECKPOINT_TRIGGER_BYTES: u64 = 16 * 1024 * 1024;
const PERIODIC_TRUNCATE_TRIGGER_BYTES: u64 = 64 * 1024 * 1024;

pub(in crate::store) fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

pub(in crate::store) fn is_sqlite_ro_wal_recovery_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen
                )
        )
    })
}

fn remove_orphan_wal_sidecars_if_delete_mode(
    connection: &mut Connection,
    path: &Path,
) -> Result<()> {
    let wal_path = sqlite_sidecar_path(path, "-wal");
    let shm_path = sqlite_sidecar_path(path, "-shm");
    if !wal_path.exists() && !shm_path.exists() {
        return Ok(());
    }
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
    let journal_mode: String = tx.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if journal_mode.eq_ignore_ascii_case("delete") {
        // Under EXCLUSIVE lock on a journal_mode=DELETE database (header bytes 18..20 == 1,1),
        // any surviving -wal/-shm files are stale orphans from an interrupted file replacement
        // and must be removed before switching to WAL mode so SQLite cannot replay stale frames.
        for sidecar in [&wal_path, &shm_path] {
            match fs::remove_file(sidecar) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("清理残留 WAL 文件 {} 失败", sidecar.display())
                    });
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub(in crate::store) fn create_all_schema(
    connection: &Connection,
    include_secondary_indexes: bool,
) -> Result<()> {
    connection.execute_batch(&format!("
        PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {SCHEMA};
        CREATE TABLE metadata (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
        CREATE TABLE flows (id TEXT PRIMARY KEY, revision INTEGER NOT NULL, started INTEGER NOT NULL,
            url TEXT NOT NULL, method TEXT NOT NULL, state TEXT NOT NULL, summary BLOB NOT NULL, {FLOW_LISTENER_PORT_COLUMN}, {FLOW_SOURCE_COLUMN}, {FLOW_STATUS_COLUMN}, {FLOW_RESPONSE_BYTES_COLUMN}, {FLOW_ELAPSED_MS_COLUMN}, {FLOW_CAPTURE_NUMBER_COLUMN}, {FLOW_RESPONSE_LENGTH_COLUMN});
        CREATE TABLE messages (flow TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE,
            side INTEGER NOT NULL, head BLOB NOT NULL, body BLOB NOT NULL,
            body_codec INTEGER NOT NULL DEFAULT 0 CHECK(typeof(body_codec)='integer' AND body_codec IN (0, 1, 2)),
            PRIMARY KEY(flow, side)) WITHOUT ROWID;
    "))?;
    if include_secondary_indexes {
        create_flows_secondary_indexes(connection)?;
    }
    websocket::create_schema(connection)?;
    websocket::create_originals(connection)?;
    websocket::create_connections(connection)?;
    websocket_notes::create_schema(connection)?;
    ext_archive::create_schema(connection)?;
    ext_archive::http_notes::create_schema(connection)?;
    ext_archive::http_highlights::create_schema(connection)?;
    plugin_storage::create_live_http_annotations_schema(connection)?;
    intruder::create_schema(connection)?;
    repeater_history::create_schema(connection)?;
    target_site_map::create_schema(connection)?;
    Ok(())
}

pub(in crate::store) fn create_flows_secondary_indexes(connection: &Connection) -> Result<()> {
    connection.execute_batch("
        CREATE INDEX IF NOT EXISTS flows_started ON flows(started DESC, id);
        CREATE INDEX IF NOT EXISTS flows_state ON flows(state);
        CREATE INDEX IF NOT EXISTS flows_source_started ON flows(source, started DESC, id);
        CREATE INDEX IF NOT EXISTS flows_source_status ON flows(source, status);
        CREATE INDEX IF NOT EXISTS flows_source_capture ON flows(source, capture_number);
        CREATE INDEX IF NOT EXISTS flows_capture_number ON flows(capture_number);
    ")?;
    Ok(())
}

impl ProjectStore {
    #[cfg(test)]
    pub fn test_actual_path(&self) -> PathBuf {
        self.actual_path()
    }

    #[cfg(test)]
    pub fn reject_writes(&self, reject: bool) {
        self.connection
            .pragma_update(None, "query_only", reject)
            .unwrap();
    }

    pub fn cancel_queries_with(&self, cancel: tokio_util::sync::CancellationToken) {
        self.connection
            .progress_handler(1000, Some(move || cancel.is_cancelled()));
    }

    pub(crate) fn cancel_queries_with_operation(
        &self,
        shutdown: CancellationToken,
        operation: CancellationToken,
    ) {
        self.connection.progress_handler(
            1000,
            Some(move || shutdown.is_cancelled() || operation.is_cancelled()),
        );
    }

    pub fn create(path: Option<&Path>) -> Result<Self> {
        if let Some(path) = path {
            ensure!(
                !crate::is_external_archive_file(path),
                "不能覆盖外部归档项目文件"
            );
            check_new_project_path(path)?;
        }
        let temporary = Some(tempfile::tempdir()?);
        let actual = temporary.as_ref().unwrap().path().join("project.mio");
        let mut create_opts = OpenOptions::new();
        create_opts.write(true).create_new(true);
        #[cfg(unix)]
        create_opts.mode(0o600);
        create_opts
            .open(&actual)
            .with_context(|| format!("不能新建项目 {}；已有文件不会被覆盖", actual.display()))?;
        let connection = Connection::open_with_flags(
            &actual,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let id = Uuid::new_v4();
        let mut store = Self {
            cache: Mutex::new(StoreCache::default()),
            connection,
            id,
            path: None,
            temporary,
            intruder_sessions: intruder::IntruderSessions::default(),
        };
        store.configure()?;
        create_all_schema(&store.connection, true)?;
        store
            .connection
            .execute("INSERT INTO metadata VALUES ('id', ?1)", [id.to_string()])?;
        store.connection.execute(
            "INSERT INTO metadata VALUES ('workspace', ?1)",
            [serde_json::to_vec(&Workspace::default())?],
        )?;
        store.checkpoint()?;
        store.record_opened_cache(Some(Workspace::default()))?;
        if let Some(path) = path {
            store.save(Some(path))?;
        }
        Ok(store)
    }

    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_cancel(path, &CancellationToken::new())
    }

    pub fn open_with_cancel(path: &Path, cancel: &CancellationToken) -> Result<Self> {
        ensure!(!cancel.is_cancelled(), "打开项目已取消");
        if crate::is_external_archive_file(path) {
            bail!("外部归档项目须通过只读导入转换，不能直接作为 MIO 项目打开；源文件未修改");
        }
        let needs_migration = {
            let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let inspect = |flags: OpenFlags| -> Result<bool> {
                ensure!(!cancel.is_cancelled(), "打开项目已取消");
                let ro_conn =
                    Connection::open_with_flags(path, flags).context("不能打开项目文件")?;
                ro_conn.busy_timeout(STORE_BUSY_TIMEOUT)?;
                let interrupt = cancel.clone();
                ro_conn.progress_handler(1000, Some(move || interrupt.is_cancelled()));
                ro_conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
                let ro_tx = ro_conn.unchecked_transaction()?;
                let app_id: i32 =
                    ro_tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
                let schema: i32 =
                    ro_tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
                ensure!(
                    app_id == APPLICATION_ID && (schema == SCHEMA || schema == LEGACY_SCHEMA),
                    "不是受支持的 MIO 项目；未修改文件"
                );
                schema_guard::validate_for_schema(&ro_tx, schema)?;
                if schema == LEGACY_SCHEMA {
                    let _id = metadata::project_id(&ro_tx)?;
                    let _workspace = metadata::workspace(&ro_tx)?;
                }
                ro_tx.commit()?;
                Ok(schema == LEGACY_SCHEMA)
            };
            match inspect(ro_flags) {
                Ok(legacy) => legacy,
                Err(err)
                    if is_sqlite_ro_wal_recovery_error(&err)
                        && sqlite_sidecar_path(path, "-wal").exists() =>
                {
                    inspect(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?
                }
                Err(err) => return Err(err),
            }
        };
        if needs_migration {
            migrate::migrate_v1_to_v2_with_cancel(path, cancel)?;
        }
        ensure!(!cancel.is_cancelled(), "打开项目已取消");
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut connection =
            Connection::open_with_flags(path, flags).context("不能打开项目文件")?;
        connection.busy_timeout(STORE_BUSY_TIMEOUT)?;
        let interrupt = cancel.clone();
        connection.progress_handler(1000, Some(move || interrupt.is_cancelled()));
        connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        let id = {
            let transaction = connection.unchecked_transaction()?;
            let app_id: i32 =
                transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
            let schema: i32 =
                transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
            ensure!(
                app_id == APPLICATION_ID && schema == SCHEMA,
                "不是受支持的 MIO 项目；未修改文件"
            );
            schema_guard::validate(&transaction)?;
            let id = metadata::project_id(&transaction)?;
            let _workspace = metadata::workspace(&transaction)?;
            transaction.commit()?;
            id
        };
        connection.pragma_update(None, "query_only", false)?;
        remove_orphan_wal_sidecars_if_delete_mode(&mut connection, path)?;
        let store = Self {
            cache: Mutex::new(StoreCache::default()),
            connection,
            id,
            path: Some(path.to_owned()),
            temporary: None,
            intruder_sessions: intruder::IntruderSessions::default(),
        };
        store.connection.progress_handler(0, None::<fn() -> bool>);
        store.configure()?;
        store.record_opened_cache(None)?;
        Ok(store)
    }

    pub(super) fn configure(&self) -> Result<()> {
        self.connection.busy_timeout(STORE_BUSY_TIMEOUT)?;
        self.connection.execute_batch(&format!(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=1000; PRAGMA journal_size_limit={WAL_JOURNAL_SIZE_LIMIT_BYTES}; PRAGMA cache_size=-4096; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=33554432; PRAGMA trusted_schema=OFF;"
        ))?;
        Ok(())
    }

    pub(super) fn record_opened_cache(&self, workspace: Option<Workspace>) -> Result<()> {
        let Some(ws) = workspace else {
            return Ok(());
        };
        let sv: i64 = self
            .connection
            .pragma_query_value(None, "schema_version", |row| row.get(0))?;
        let dv: i64 = self
            .connection
            .pragma_query_value(None, "data_version", |row| row.get(0))?;
        let tc = query_total_changes(&self.connection)?;
        if let Ok(mut guard) = self.cache.lock() {
            guard.validated_schema = Some((sv, dv));
            guard.workspace = Some(WorkspaceCacheEntry {
                data_version: dv,
                schema_version: sv,
                total_changes: tc,
                workspace: Arc::new(ws),
            });
        }
        Ok(())
    }

    pub(super) fn clear_connection_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            *guard = StoreCache::default();
        }
    }

    pub(super) fn actual_path(&self) -> PathBuf {
        self.path
            .clone()
            .unwrap_or_else(|| self.temporary.as_ref().unwrap().path().join("project.mio"))
    }

    pub(crate) fn query_path(&self) -> PathBuf {
        self.actual_path()
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        let (busy, _, _): (i32, i32, i32) =
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        ensure!(busy == 0, "项目仍被其它连接占用，WAL 尚未完全合并");
        Ok(())
    }

    pub(crate) fn checkpoint_passive_if_needed(&self) -> Result<()> {
        let wal_path = sqlite_sidecar_path(&self.actual_path(), "-wal");
        let wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        if wal_bytes < PERIODIC_CHECKPOINT_TRIGGER_BYTES {
            return Ok(());
        }
        let (busy, log, checkpointed): (i32, i32, i32) = self.connection.query_row(
            "PRAGMA wal_checkpoint(PASSIVE)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if busy == 0
            && log >= 0
            && checkpointed >= log
            && wal_bytes >= PERIODIC_TRUNCATE_TRIGGER_BYTES
        {
            struct TimeoutGuard<'a>(&'a Connection);
            impl Drop for TimeoutGuard<'_> {
                fn drop(&mut self) {
                    let _ = self.0.busy_timeout(STORE_BUSY_TIMEOUT);
                }
            }
            let _guard = TimeoutGuard(&self.connection);
            let _ = self.connection.busy_timeout(Duration::from_millis(50));
            let _ = self.connection.query_row(
                "PRAGMA wal_checkpoint(TRUNCATE)",
                [],
                |row| Ok((row.get::<_, i32>(0)?, row.get::<_, i32>(1)?, row.get::<_, i32>(2)?)),
            );
        }
        Ok(())
    }

    pub fn close(self) -> Result<()> {
        self.clear_connection_cache();
        self.connection
            .close()
            .map_err(|(_, error)| error)
            .context("关闭项目数据库失败")?;
        if let Some(temporary) = self.temporary {
            temporary.close().context("清理临时项目目录失败")?;
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> Result<u64> {
        crate::sys_metrics::measure_project_disk_bytes(&self.actual_path())
    }
}
