use crate::{
    error::{check_not_invalidated, framework_error, fw, observe_duckdb_error},
    metadata::discover_indexes,
    worker::{Metadata, WorkerOutput, WorkerRuntime, run},
};
use duckdb::{Connection, InterruptHandle};
use modorch::prelude::*;
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use modorch_fedengine_datasource::DataSourceRegistry;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
pub(super) struct DuckdbRuntime {
    pub(super) metrics: Arc<EngineMetrics>,
    pub(super) root: Arc<Mutex<crate::instance::RootConnection>>,
    pub(super) fatal_invalidated: Arc<AtomicBool>,
    pub(super) slots: Arc<Semaphore>,
    pub(super) tasks: TaskScheduler,
    pub(super) config: Arc<Config>,
    pub(super) registry: ServiceHandle<DataSourceRegistry>,
    pub(super) storage: Option<ServiceHandle<ManagementStorage>>,
    pub(super) hub: modorch::EventHub,
}
#[async_trait]
impl ExecutionPort for DuckdbRuntime {
    async fn submit(
        &self,
        request: ExecuteRequest,
        ownership: Box<dyn Send>,
    ) -> Result<RuntimeReply> {
        check_not_invalidated(&self.fatal_invalidated)?;
        let wait = Duration::from_millis(self.config.duckdb.acquire_timeout_ms)
            .min(request.deadline.saturating_duration_since(Instant::now()));
        let waiting = GaugeGuard::enter(self.metrics.worker_waiters.clone());
        let permit = tokio::select! {
            _=request.cancel.cancelled()=>return Err(EngineError::new("57014","query canceled before worker admission")),
            p=tokio::time::timeout(wait,self.slots.clone().acquire_owned())=>p.map_err(|_|EngineError::new("53300","worker pool acquisition timed out"))?.map_err(|_|EngineError::new("57P01","engine stopped"))?
        };
        drop(waiting);
        self.metrics.admitted.fetch_add(1, Ordering::Relaxed);
        let metrics = self.metrics.clone();
        let root = self.root.clone();
        let fatal_invalidated = self.fatal_invalidated.clone();
        let config = self.config.clone();
        let registry = self.registry.acquire().map_err(framework_error)?;
        let (meta_tx, meta_rx) = oneshot::channel();
        let (tx, rx) = mpsc::channel(config.duckdb.result_channel_batches);
        let interrupt: Arc<Mutex<Option<Arc<InterruptHandle>>>> = Arc::new(Mutex::new(None));
        let monitor_handle = interrupt.clone();
        let cancel = request.cancel.clone();
        let token = cancel.clone();
        let finished = CancellationToken::new();
        let done = finished.clone();
        let deadline = request.deadline;
        let prepare = request.prepare_only;
        let sql = request.sql.clone();
        let generations = request.generations.clone();
        let kind = request.kind;
        let operation_id = uuid::Uuid::new_v4().to_string();
        let fingerprint = Sha256::digest(request.sql.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        self.tasks.spawn(move |shutdown|async move{
            tokio::select!{biased;_=done.cancelled()=>return Ok(()),_=token.cancelled()=>{},_=shutdown.cancelled()=>{},_=tokio::time::sleep_until(deadline.into())=>{}}
            token.cancel();
            interrupt_until_finished(monitor_handle, done).await;
            Ok(())
        }).map_err(framework_error)?;
        // Cancellation must keep observing a worker until its captures actually
        // leave scope, including submission failure and panic unwinding.
        let finished_guard = finished.drop_guard();
        let ddl_source = request.ddl_source.clone();
        let deferred = self.storage.is_some() && ddl_source.is_some() && !prepare;
        let (completion_tx, completion_rx) = oneshot::channel();
        let completion_tx = deferred.then_some(completion_tx);
        let completion_sender = tx.clone();
        let submitted=self.tasks.spawn_blocking_io(move |_|{
            let _finished=finished_guard;
            let _span = tracing::info_span!("execution", %operation_id, %fingerprint, operation=?kind, principal=%request.principal, session_id=request.session_id, sources=?request.generations.keys().collect::<Vec<_>>()).entered();
            let _worker=GaugeGuard::enter(metrics.active_workers.clone());
            let started = Instant::now();
            tracing::info!(prepare_only=prepare,"execution running");
            let _owned=(ownership,permit);
            let mut metadata=Some(meta_tx);
            let result=(||->Result<()>{
                if request.cancel.is_cancelled(){return Err(EngineError::new("57014","query canceled before start"));}
                let cloning = Instant::now();
                let (conn, pg_adapter_loaded, fetch_metrics_cache) = {
                    let guard = root.lock().unwrap();
                    (
                        guard.clone_checked("query_submit")?,
                        guard.pg_adapter_loaded,
                        guard.fetch_metrics_cache.clone(),
                    )
                };
                if cloning.elapsed()>Duration::from_millis(100) { tracing::debug!(elapsed_ms=cloning.elapsed().as_secs_f64()*1000., "query connection acquisition delayed"); }
                conn.execute_batch(modorch_fedengine_pg_compat::EXECUTION_SETTINGS)
                    .map_err(|e| observe_duckdb_error(e, &fatal_invalidated, "execution_settings"))?;
                let session_tz = request.session_timezone.trim();
                if !session_tz.is_empty() && !session_tz.eq_ignore_ascii_case("UTC") {
                    conn.execute_batch(&format!("SET TimeZone={};", quote_literal(session_tz)))
                        .map_err(|e| observe_duckdb_error(e, &fatal_invalidated, "session_timezone"))?;
                }
                *interrupt.lock().unwrap()=Some(conn.interrupt_handle());
                if request.cancel.is_cancelled(){return Err(EngineError::new("57014","query canceled before execution"));}
                if request.metadata.is_some(){conn.execute_batch("SET lambda_syntax='ENABLE_SINGLE_ARROW'; BEGIN TRANSACTION").map_err(|e| observe_duckdb_error(e, &fatal_invalidated, "metadata_begin"))?;}
                let result=run(&conn,&request,&config,&registry,WorkerOutput{sender:&tx,metadata:&mut metadata,completion:completion_tx},WorkerRuntime{metrics:&metrics,pg_adapter_loaded,fetch_metrics_cache:&fetch_metrics_cache});
                if let Err(ref err) = result
                    && err.sqlstate == "XX000"
                    && let Err(probe) = conn.query_row("SELECT 1", [], |_| Ok(()))
                {
                    let _ = observe_duckdb_error(probe, &fatal_invalidated, "query_worker");
                }
                if request.metadata.is_some(){let _=conn.execute_batch("ROLLBACK");}
                *interrupt.lock().unwrap()=None;
                result
            })();
            if result.is_ok() { metrics.completed.fetch_add(1,Ordering::Relaxed); }
            if let Err(mut error)=result{
                metrics.failed.fetch_add(1,Ordering::Relaxed);
                if error.sqlstate=="57014" {metrics.canceled.fetch_add(1,Ordering::Relaxed);}
                if error.outcome_unknown {metrics.unknown_writes.fetch_add(1,Ordering::Relaxed);}
                if error.outcome_unknown {error.message=format!("{}; operation_id={operation_id}",error.message);}
                if let Some(source)=&request.ddl_source&& error.outcome_unknown {let _=registry.invalidate(source,true);metrics.metadata_stale.fetch_add(1,Ordering::Relaxed);}
                tracing::warn!(operation=?kind,sqlstate=error.sqlstate,outcome_unknown=error.outcome_unknown,"execution ended with error");
                if let Some(m)=metadata.take(){let _=m.send(Err(error));}else{let _=tx.try_send(ResultChunk::Error(error));}
            }
            metrics.execution_micros.fetch_add(started.elapsed().as_micros().min(u64::MAX as u128) as u64,Ordering::Relaxed);
            tracing::info!(elapsed_ms=started.elapsed().as_millis(),"worker exited");
            Ok(())
        });
        let job = match submitted {
            Ok(job) => job,
            Err(error) => {
                cancel.cancel();
                return Err(framework_error(error));
            }
        };
        let (prepare_job, ddl_job) = if prepare {
            (Some(job), None)
        } else {
            (None, Some(job))
        };
        if let Some(storage) = &self.storage
            && let Some(source) = ddl_source
            && let Some(job) = ddl_job
        {
            let hub = self.hub.clone();
            let registry = self.registry.acquire().map_err(framework_error)?;
            let storage = storage.acquire().map_err(framework_error)?;
            let static_mode = !self.config.management.enabled;
            let timeout = Duration::from_millis(self.config.management.request_timeout_ms);
            self.tasks.spawn(move |_| async move {
                // wait_finished, rather than wait, guarantees lease/fence release.
                job.wait_finished().await?;
                let confirmed = completion_rx.await.ok();
                let needs_refresh = (confirmed.is_some() && static_mode)
                    || registry
                        .get(&source)
                        .is_ok_and(|s| s.stale.load(Ordering::SeqCst));
                let fresh = !needs_refresh || crate::ddl_refresh::refresh(&hub, &storage, &registry, &source, timeout.min(deadline.saturating_duration_since(Instant::now()))).await;
                if let Some(mut completion) = confirmed {
                    if !fresh {
                        completion.notices.push((uuid::Uuid::new_v4().to_string(), "DDL committed; metadata refresh failed or is still pending. Inspect the source management status before issuing further statements; do not retry the DDL.".into()));
                    }
                    let _ = completion_sender.send(ResultChunk::Complete(completion)).await;
                }
                Ok(())
            }).map_err(framework_error)?;
        }
        // Scheduler owns the worker independently of the waiting caller.
        let meta = meta_rx
            .await
            .map_err(|_| EngineError::new("XX000", "worker exited without metadata"));
        if let Some(job) = prepare_job {
            // Prepare workers have already finished; wait for the blocking wrapper to drop
            // its instance/source leases and slot permit before returning to the caller.
            let _ = job.wait_finished().await;
        }
        match meta?? {
            Metadata {
                columns,
                parameters,
            } if prepare => Ok(RuntimeReply::Prepared(PreparedDescriptor {
                namespace_version: 0,
                database_version: None,
                sql,
                parameters,
                columns,
                generations,
                kind,
            })),
            Metadata { columns, .. } => Ok(RuntimeReply::Accepted(AcceptedExecution::new(
                columns,
                kind,
                ExecutionStream {
                    receiver: rx,
                    cancel,
                },
            ))),
        }
    }
    async fn indexes(
        &self,
        source: DataSourceId,
        ownership: Box<dyn Send>,
    ) -> Result<Vec<RemoteIndex>> {
        check_not_invalidated(&self.fatal_invalidated)?;
        let state = self
            .registry
            .acquire()
            .map_err(framework_error)?
            .get(&source)?;
        let def = state.definition.clone();
        let root = self.root.clone();
        let slots = self.slots.clone();
        let waiting = GaugeGuard::enter(self.metrics.worker_waiters.clone());
        let metrics = self.metrics.clone();
        let permit = tokio::time::timeout(
            Duration::from_millis(self.config.duckdb.acquire_timeout_ms),
            slots.acquire_owned(),
        )
        .await
        .map_err(|_| EngineError::new("53300", "metadata worker acquisition timed out"))?
        .map_err(|_| EngineError::new("57P01", "engine stopped"))?;
        drop(waiting);
        let fatal_invalidated = self.fatal_invalidated.clone();
        self.tasks
            .spawn_blocking_io(move |_| {
                let _worker = GaugeGuard::enter(metrics.active_workers.clone());
                let _keep = (ownership, permit);
                let conn = root.lock().unwrap().clone_checked("indexes").map_err(fw)?;
                let result = discover_indexes(&conn, &def);
                if let Err(ref err) = result
                    && err.sqlstate == "XX000"
                    && let Err(probe) = conn.query_row("SELECT 1", [], |_| Ok(()))
                {
                    let _ = observe_duckdb_error(probe, &fatal_invalidated, "indexes");
                }
                Ok(result)
            })
            .map_err(framework_error)?
            .wait_finished()
            .await
            .map_err(framework_error)?
    }
}

impl DuckdbRuntime {
    async fn isolated_io<T, F>(
        &self,
        cancel: CancellationToken,
        ownership: Box<dyn Send>,
        operation: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, &Config, &CancellationToken) -> Result<T> + Send + 'static,
    {
        let mut config = (*self.config).clone();
        let budget = crate::memory::parse_memory_limit_bytes(&config.duckdb.memory_limit)
            .unwrap_or(1024 * 1024 * 1024)
            .saturating_add((config.management.metadata_operation_memory_mb as u64) * 1024 * 1024);
        let (pressure, rss, psi) = crate::memory::sample_pressure(budget, Some(&self.metrics));
        if pressure != crate::memory::MemoryPressure::Normal {
            tracing::warn!(
                ?pressure,
                rss_bytes=?rss,
                budget_bytes=budget,
                psi_some_avg10=?psi.map(|p| p.some_avg10),
                psi_full_avg10=?psi.map(|p| p.full_avg10),
                psi_stalled=?psi.map(|p| p.stalled),
                "isolated collector observed elevated memory pressure"
            );
        }
        config.duckdb.database_path = ":memory:".into();
        config.duckdb.threads = 1;
        config.duckdb.memory_limit = format!(
            "{}MB",
            (config.management.metadata_operation_memory_mb / 2).min(128)
        );
        let directory = std::path::Path::new(&config.duckdb.temp_directory)
            .join(format!("metadata-{}", uuid::Uuid::new_v4()));
        config.duckdb.temp_directory = directory.to_string_lossy().into();
        let handle = Arc::new(Mutex::new(None));
        let monitor_handle = handle.clone();
        let done = CancellationToken::new();
        let monitor_done = done.clone();
        let token = cancel.clone();
        self.tasks.spawn(move |shutdown|async move {
            tokio::select!{biased;_=monitor_done.cancelled()=>return Ok(()),_=token.cancelled()=>{},_=shutdown.cancelled()=>{}}
            token.cancel();
            interrupt_until_finished(monitor_handle,monitor_done).await;
            Ok(())
        }).map_err(framework_error)?;
        let finished = done.drop_guard();
        self.tasks
            .spawn_blocking_io(move |_| {
                let _finished = finished;
                let _ownership = ownership;
                struct Temporary(std::path::PathBuf);
                impl Drop for Temporary {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let _directory = Temporary(directory);
                Ok((|| {
                    if cancel.is_cancelled() {
                        return Err(EngineError::new("57014", "metadata capture canceled"));
                    }
                    let _memory = crate::memory::Stage::new("isolated_collector");
                    let conn = crate::instance::initialize_local_isolated(&config)
                        .map_err(framework_error)?;
                    *handle.lock().unwrap() = Some(conn.interrupt_handle());
                    operation(&conn, &config, &cancel)
                })())
            })
            .map_err(framework_error)?
            .wait_finished()
            .await
            .map_err(framework_error)?
    }
    async fn isolated(
        &self,
        revision: SourceRevision,
        cancel: CancellationToken,
        ownership: Box<dyn Send>,
        inspect: bool,
    ) -> Result<ControlOutcome> {
        self.isolated_io(cancel, ownership, move |conn, config, cancel| {
            crate::control::attach(conn, config, &revision.effective_definition())?;
            if inspect {
                let schemas = crate::catalog::discover(conn, &revision.effective_definition())?;
                return Ok(ControlOutcome {
                    schemas,
                    catalog: None,
                    restored_previous: false,
                    error: None,
                });
            }
            let mut revision = revision;
            if !config.management.enabled {
                // Static allowlists may include not-yet-created schemas.
                // A confirmed DROP SCHEMA must still refresh the remaining catalog.
                let available = crate::catalog::discover(conn, &revision.effective_definition())?;
                revision
                    .bindings
                    .retain(|b| available.contains(&b.remote_schema));
            }
            let mut snapshot = crate::catalog::capture_bounded(
                conn,
                &revision,
                (config.management.metadata_operation_memory_mb as usize) * 1024 * 1024 / 8,
            )?;
            let spool_limit =
                (config.management.metadata_operation_memory_mb as u64).saturating_mul(1024 * 1024);
            if snapshot.objects.len() >= 512 {
                let mut spool = crate::memory::BoundedTempSpool::new(
                    &config.duckdb.temp_directory,
                    spool_limit,
                );
                let payload = serde_json::to_vec(&snapshot)
                    .map_err(|_| EngineError::new("XX000", "snapshot serialization failed"))?;
                spool.write_chunk(&payload, None)?;
                let restored: CatalogSnapshot = serde_json::from_slice(&spool.read_all()?)
                    .map_err(|_| EngineError::new("XX000", "snapshot spool decode failed"))?;
                let _ = spool.bytes_written();
                snapshot = restored;
            }
            if cancel.is_cancelled() {
                return Err(EngineError::new("57014", "metadata capture canceled"));
            }
            Ok(ControlOutcome {
                schemas: vec![],
                catalog: Some(snapshot),
                restored_previous: false,
                error: None,
            })
        })
        .await
    }
}
#[async_trait]
impl RuntimeControlPort for DuckdbRuntime {
    async fn discover_databases(
        &self,
        connection: SourceConnection,
        cancel: CancellationToken,
        ownership: Box<dyn Send>,
    ) -> Result<Vec<DatabaseCandidate>> {
        self.isolated_io(cancel, ownership, move |conn, config, cancel| {
            crate::discovery::discover(conn, config, &connection, cancel)
        })
        .await
    }
    async fn capture(
        &self,
        revision: SourceRevision,
        cancel: CancellationToken,
        ownership: Box<dyn Send>,
    ) -> Result<CatalogSnapshot> {
        self.isolated(revision, cancel, ownership, false)
            .await?
            .catalog
            .ok_or_else(|| EngineError::new("XX000", "collector returned no snapshot"))
    }
    async fn inspect(
        &self,
        revision: SourceRevision,
        cancel: CancellationToken,
        ownership: Box<dyn Send>,
    ) -> Result<ControlOutcome> {
        self.isolated(revision, cancel, ownership, true).await
    }
    async fn control(
        &self,
        action: ControlAction,
        ownership: Box<dyn Send>,
    ) -> Result<ControlOutcome> {
        check_not_invalidated(&self.fatal_invalidated)?;
        let started = Instant::now();
        let root = self.root.clone();
        let fatal_invalidated = self.fatal_invalidated.clone();
        let config = self.config.clone();
        // Control work has independent scheduler quota; it never waits for query slots.
        self.tasks
            .spawn_blocking_io(move |_| {
                let _ownership = ownership;
                let conn = root.lock().unwrap().clone_checked("control").map_err(fw)?;
                let result = crate::control::execute(&conn, &config, action);
                if let Err(ref err) = result
                    && err.sqlstate == "XX000"
                    && let Err(probe) = conn.query_row("SELECT 1", [], |_| Ok(()))
                {
                    let _ = observe_duckdb_error(probe, &fatal_invalidated, "control");
                }
                tracing::debug!(
                    elapsed_ms = started.elapsed().as_secs_f64() * 1000.,
                    "management live instance mutation finished"
                );
                Ok(result)
            })
            .map_err(framework_error)?
            .wait_finished()
            .await
            .map_err(framework_error)?
    }
}

/// DuckDB clears the interrupt flag at the start of a native statement. An
/// execution has setup/describe/stream/cleanup statements, so one interrupt can
/// be consumed before the expensive statement begins. Keep cancellation armed
/// until the actual worker exits; never infer that a write rolled back.
async fn interrupt_until_finished(
    handle: Arc<Mutex<Option<Arc<InterruptHandle>>>>,
    done: CancellationToken,
) {
    loop {
        if done.is_cancelled() {
            return;
        }
        let current = handle.lock().unwrap().clone();
        if let Some(current) = current {
            current.interrupt();
        }
        tokio::select! {biased;_=done.cancelled()=>return, _=tokio::time::sleep(Duration::from_millis(20))=>{}}
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use crate::error::engine_error;
    #[tokio::test]
    async fn cancellation_survives_native_statement_reset_and_drains_monitor() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("SET threads=1").unwrap();
        let interrupt = conn.interrupt_handle();
        interrupt.interrupt();
        assert_eq!(
            conn.query_row("SELECT 1", [], |r| r.get::<_, i32>(0))
                .unwrap(),
            1,
            "a new native statement resets an earlier interrupt"
        );
        let handle = Arc::new(Mutex::new(Some(interrupt.clone())));
        let done = CancellationToken::new();
        let monitor = tokio::spawn(interrupt_until_finished(handle, done.clone()));
        // Allow the initial interrupt to precede the next native statement,
        // exactly the setup -> describe/execute race of a canceled worker.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let exit = done.drop_guard();
        let mut worker = tokio::task::spawn_blocking(move || {
            let _exit = exit;
            conn.query_row(
                "SELECT sum(a.i*b.i) FROM range(1000000000) a(i), range(1000000000) b(i)",
                [],
                |r| r.get::<_, i64>(0),
            )
        });
        let result = tokio::time::timeout(Duration::from_secs(3), &mut worker).await;
        if result.is_err() {
            // Clean up even when this assertion regresses, instead of leaving
            // an unkillable blocking test task at runtime shutdown.
            interrupt.interrupt();
            let _ = worker.await;
            monitor.await.unwrap();
            panic!("cancellation was lost when the native statement reset its interrupt flag");
        }
        let error = result.unwrap().unwrap().unwrap_err();
        assert_eq!(engine_error(error).sqlstate, "57014");
        tokio::time::timeout(Duration::from_secs(1), monitor)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn isolated_extension_cancellation_holds_leases_until_worker_exits() {
        use std::sync::atomic::AtomicBool;
        struct LeaseWitness(Arc<AtomicBool>);
        impl Drop for LeaseWitness {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let witness = LeaseWitness(released.clone());
        let done = CancellationToken::new();
        let cancel = CancellationToken::new();
        let conn = Connection::open_in_memory().unwrap();
        let interrupt = conn.interrupt_handle();
        let handle = Arc::new(Mutex::new(Some(interrupt)));
        let cancel_mon = cancel.clone();
        let done_mon = done.clone();
        let monitor = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = done_mon.cancelled() => return,
                _ = cancel_mon.cancelled() => {}
            }
            interrupt_until_finished(handle, done_mon).await;
        });

        let guard = done.drop_guard();
        let worker = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _lease = witness;
            conn.query_row(
                "SELECT count(*) FROM range(100000000) a(i), range(100000000) b(i)",
                [],
                |r| r.get::<_, i64>(0),
            )
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Before interrupting/exit, lease MUST still be held!
        assert!(!released.load(Ordering::SeqCst));
        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_err());
        assert!(released.load(Ordering::SeqCst));
        tokio::time::timeout(Duration::from_secs(1), monitor)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn fatal_invalidation_rejects_future_work_without_deleting_local_db() {
        let flag = AtomicBool::new(false);
        let source_err = duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                "FATAL Error: FQE_SOURCE_ERROR {\"source_error\":{\"message\":\"remote\"}}".into(),
            ),
        );
        let mapped = observe_duckdb_error(source_err, &flag, "test_source");
        assert!(!flag.load(Ordering::SeqCst));
        assert!(check_not_invalidated(&flag).is_ok());
        let _ = mapped;

        let dir = std::env::temp_dir().join(format!("fedengine-fatal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("meta.duckdb");
        std::fs::write(&db_path, b"keep-authoritative-state").unwrap();

        let fatal_err = duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                "FATAL Error: database has been invalidated because of a previous fatal error"
                    .into(),
            ),
        );
        let _ = observe_duckdb_error(fatal_err, &flag, "test_fatal");
        assert!(flag.load(Ordering::SeqCst));
        let err = check_not_invalidated(&flag).unwrap_err();
        assert_eq!(err.sqlstate, "57P01");
        assert!(err.message.contains("restart required"));
        assert!(db_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
