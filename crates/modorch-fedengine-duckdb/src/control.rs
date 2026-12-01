use crate::{
    catalog::{capture, discover},
    error::engine_error,
    storage,
};
use duckdb::Connection;
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use modorch_fedengine_datasource::DataSourceRegistry;

pub(super) fn load_extension(
    conn: &Connection,
    config: &Config,
    kind: DataSourceKind,
) -> Result<()> {
    let extension = kind.extension();
    let canonical = crate::extensions::canonical_extension_key(extension);
    let ext_name = crate::extensions::extension_module_name(extension);
    // The verified native code belongs to the instance. Subsequent attachments
    // must not re-read its on-disk binary while holding the instance barrier.
    let loaded: bool = conn
        .query_row(
            "SELECT COALESCE(BOOL_OR(loaded), false) FROM duckdb_extensions() WHERE extension_name=?",
            [&ext_name],
            |row| row.get(0),
        )
        .map_err(engine_error)?;
    if loaded {
        return Ok(());
    }
    let d = &config.duckdb;
    let dirs = modorch_fedengine_core::plugins::extension_directories(d);
    let is_local_custom = crate::extensions::provisioned_in_config(d, extension)?;
    // Never overwrite locally provisioned custom extensions from the upstream repo.
    if d.install_extensions && !is_local_custom {
        conn.execute_batch("SET custom_extension_repository='https://extensions.duckdb.org'")
            .map_err(engine_error)?;
        conn.execute_batch(&format!("INSTALL {canonical}"))
            .map_err(engine_error)?;
    }
    if !dirs.is_empty() && (is_local_custom || !d.install_extensions) {
        let verified_path = crate::extensions::verify_extension_path(d, extension)?;
        let path_str = verified_path
            .to_str()
            .ok_or_else(|| EngineError::config("extension path must be valid UTF-8"))?;
        conn.execute_batch(&format!("LOAD {}", quote_literal(path_str)))
            .map_err(engine_error)?;
    } else {
        conn.execute_batch(&format!("LOAD {ext_name}"))
            .map_err(engine_error)?;
    }
    let settings = match canonical {
        "postgres" => format!(
            "SET pg_connection_cache=true; SET pg_connection_limit={}",
            d.pool_max_connections
        ),
        "mysql" => format!(
            "SET mysql_time_as_time=true; SET mysql_pool_size={}; SET mysql_pool_acquire_mode='wait'; SET mysql_pool_wait_timeout_millis={}",
            d.pool_max_connections, d.pool_wait_timeout_ms
        ),
        "oracle" => format!(
            "SET oracle_connection_cache=true; SET oracle_connection_limit={}",
            d.pool_max_connections
        ),
        "sqlserver" => format!(
            "SET sqlserver_connection_cache=true; SET sqlserver_connection_limit={}",
            d.pool_max_connections
        ),
        "odbc_catalog" => format!(
            "SET odbc_catalog_connection_cache=true; SET odbc_catalog_connection_limit={}; SET odbc_catalog_pool_wait_timeout_millis={}",
            d.pool_max_connections, d.pool_wait_timeout_ms
        ),
        _ => String::new(),
    };
    if !settings.is_empty() {
        conn.execute_batch(&settings).map_err(engine_error)?;
    }
    Ok(())
}
pub(super) fn attach(
    conn: &Connection,
    config: &Config,
    source: &DataSourceDefinition,
) -> Result<()> {
    validate_source(source)?;
    let kind = source.kind;
    load_extension(conn, config, kind)?;
    let plan = crate::credentials::attach_plan(
        crate::credentials::SecretSource {
            reference: &source.secret_ref,
            directory: &config.management.credentials_directory,
            namespace: source.namespace.as_deref(),
        },
        kind,
        &source.catalog_alias,
        source.read_only,
        &source.default_schema,
        source.organization.as_ref().map(|o| o.as_ref()),
    )?;
    if let Some(secret_sql) = &plan.secret_sql {
        conn.execute_batch(secret_sql).map_err(engine_error)?;
    }
    conn.execute_batch(&plan.attach_sql).map_err(engine_error)?;
    let result = verify_capability(conn, config, source);
    if result.is_err() {
        let _ = detach(conn, &source.catalog_alias);
    }
    result
}
fn verify_capability(
    conn: &Connection,
    config: &Config,
    source: &DataSourceDefinition,
) -> Result<()> {
    if let Some(capability) = config.capabilities.iter().find(|c| c.source == source.id) {
        let extension = source.kind.extension();
        let version: String = conn
            .query_row(
                "SELECT extension_version FROM duckdb_extensions() WHERE extension_name=?",
                [format!("{extension}_scanner")],
                |r| r.get(0),
            )
            .map_err(engine_error)?;
        let query = if source.kind.is_postgres_family() {
            Some("SELECT current_setting('server_version') AS version")
        } else if source.kind.is_mysql_family() {
            Some("SELECT VERSION() AS version")
        } else if source.kind == DataSourceKind::Oracle {
            Some("SELECT banner AS version FROM v$version WHERE ROWNUM = 1")
        } else if source.kind == DataSourceKind::Sqlserver {
            Some("SELECT CAST(SERVERPROPERTY('ProductVersion') AS VARCHAR(128)) AS version")
        } else {
            None
        };
        if let Some(query) = query {
            let remote: String = conn
                .query_row(
                    &format!(
                        "SELECT version FROM {extension}_query({}, {})",
                        quote_literal(&source.catalog_alias),
                        quote_literal(query)
                    ),
                    [],
                    |r| r.get(0),
                )
                .map_err(engine_error)?;
            if version != capability.extension_version || remote != capability.remote_version {
                return Err(EngineError::config(
                    "capability extension/remote version does not match",
                ));
            }
        } else if version != capability.extension_version {
            return Err(EngineError::config(
                "capability extension version does not match",
            ));
        }
    }
    Ok(())
}
pub(super) fn detach(conn: &Connection, alias: &str) -> Result<()> {
    conn.execute_batch(&format!("DETACH {}", quote_identifier(alias)))
        .map_err(engine_error)
}
pub(super) fn execute(
    conn: &Connection,
    config: &Config,
    action: ControlAction,
) -> Result<ControlOutcome> {
    let mut outcome = ControlOutcome {
        schemas: vec![],
        catalog: None,
        restored_previous: false,
        error: None,
    };
    match action {
        ControlAction::Mount { previous, next } => {
            if let Some(old) = &previous {
                detach(conn, &old.definition.catalog_alias)?;
            }
            if let Some(next) = next
                && let Err(error) = attach(conn, config, &next.effective_definition())
            {
                let strict = config
                    .management
                    .mysql_identity_policy
                    .resets(next.definition.kind);
                if !strict && let Some(old) = &previous {
                    outcome.restored_previous =
                        attach(conn, config, &old.effective_definition()).is_ok();
                }
                outcome.error = Some(error);
            }
        }
        ControlAction::ClearCache(revision) => {
            conn.execute_batch(&crate::extensions::clear_cache_sql(
                revision.definition.kind.extension(),
                &revision.definition.catalog_alias,
            ))
            .map_err(engine_error)?;
        }
    }
    Ok(outcome)
}
/// Startup reattaches desired definitions and records a distinct recovery operation.
pub(super) fn recover(
    conn: &Connection,
    config: &Config,
    registry: &DataSourceRegistry,
) -> Result<()> {
    let state = storage::read_heads(conn)?;
    for source in state.sources.values().filter(|s| !s.deleted) {
        if !source.desired_enabled {
            if source.status != SourceStatus::Registered {
                let incarnation = source.incarnation.clone();
                storage::transaction(
                    conn,
                    Box::new(move |state| {
                        let source = state.sources.get_mut(&incarnation).unwrap();
                        source.status = SourceStatus::Disabled;
                        source.current_operation = None;
                        Ok(())
                    }),
                )?;
            }
            continue;
        }
        let mut desired = state
            .revision(&source.incarnation, source.desired_revision)?
            .clone();
        let strict_identity = config.management.mysql_identity_policy.resets(source.kind);
        if strict_identity {
            // No claim of identifying a specific offline DROP/CREATE: the whole
            // attachment receives a fresh epoch when continuity cannot be proved.
            desired.revision = desired
                .revision
                .checked_add(1)
                .ok_or_else(|| EngineError::new("54000", "source revision exhausted"))?;
            let revision = desired.clone();
            storage::transaction(
                conn,
                Box::new(move |state| {
                    state
                        .sources
                        .get_mut(&revision.incarnation)
                        .unwrap()
                        .desired_revision = revision.revision;
                    state.revisions.insert(revision.key(), revision);
                    Ok(())
                }),
            )?;
        }
        let operation_id = uuid::Uuid::new_v4().to_string();
        let incarnation = source.incarnation.clone();
        let now = chrono::Utc::now().to_rfc3339();
        let recovery = ManagementOperation {
            id: operation_id.clone(),
            idempotency_key: format!("recovery:{operation_id}"),
            parameter_digest: "startup-reconciliation".into(),
            incarnation: incarnation.clone(),
            namespace: source.namespace.clone(),
            target_revision: desired.revision,
            action: ManagementAction::Apply {
                id: source.id.clone(),
                target: SourceTarget {
                    incarnation: incarnation.clone(),
                    expected_revision: desired.revision,
                },
            },
            status: OperationStatus::Running,
            phase: "Recovering".into(),
            result_schemas: None,
            error: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let operation_key = operation_id.clone();
        storage::transaction(
            conn,
            Box::new(move |state| {
                state
                    .sources
                    .get_mut(&recovery.incarnation)
                    .unwrap()
                    .current_operation = Some(operation_key.clone());
                state.operations.insert(operation_key, recovery);
                Ok(())
            }),
        )?;
        let result = attach(conn, config, &desired.effective_definition())
            .and_then(|_| capture(conn, &desired));
        let (effective, catalog, error) = match result {
            Ok(catalog) => (Some(desired.clone()), Some(catalog), None),
            Err(error) => {
                let _ = detach(conn, &desired.definition.catalog_alias);
                let fallback = source
                    .applied_revision
                    .filter(|_| !strict_identity)
                    .filter(|r| *r != desired.revision)
                    .and_then(|r| state.revision(&incarnation, r).ok())
                    .cloned();
                let restored = fallback.as_ref().and_then(|r| {
                    attach(conn, config, &r.effective_definition())
                        .and_then(|_| capture(conn, r))
                        .ok()
                });
                if restored.is_some() {
                    (fallback, restored, Some(error.to_string()))
                } else {
                    let _ = detach(conn, &desired.definition.catalog_alias);
                    (None, None, Some(error.to_string()))
                }
            }
        };
        let mut catalog = catalog;
        let generation = source.generation + 1;
        if let Some(catalog) = &mut catalog {
            catalog.generation = generation;
        }
        let incarnation_update = incarnation.clone();
        let operation_update = operation_id.clone();
        let applied = effective.as_ref().map(|r| r.revision);
        let succeeded = error.is_none();
        storage::transaction(
            conn,
            Box::new(move |state| {
                let source = state.sources.get_mut(&incarnation_update).unwrap();
                source.status = if applied.is_some() {
                    SourceStatus::Active
                } else {
                    SourceStatus::Degraded
                };
                source.last_error = error.clone();
                source.generation = generation;
                if let Some(applied) = applied {
                    source.applied_revision = Some(applied);
                }
                if let Some(catalog) = catalog {
                    source.catalog_snapshot = Some(catalog.id.clone());
                    state.catalogs.insert(catalog.id.clone(), catalog);
                } else if let Some(catalog) = source
                    .catalog_snapshot
                    .as_ref()
                    .and_then(|id| state.catalogs.get_mut(id))
                {
                    catalog.stale = true;
                }
                let operation = state.operations.get_mut(&operation_update).unwrap();
                operation.phase = "Publishing".into();
                operation.error = error;
                Ok(())
            }),
        )?;
        if let Some(effective) = effective {
            registry.publish(
                effective.effective_definition(),
                incarnation.clone(),
                effective.revision,
                generation,
            );
        }
        storage::transaction(
            conn,
            Box::new(move |state| {
                let operation = state.operations.get_mut(&operation_id).unwrap();
                operation.status = if succeeded {
                    OperationStatus::Succeeded
                } else {
                    OperationStatus::Failed
                };
                operation.phase = "Complete".into();
                operation.updated_at = chrono::Utc::now().to_rfc3339();
                state
                    .sources
                    .get_mut(&incarnation)
                    .unwrap()
                    .current_operation = None;
                state.prune_catalogs(3);
                Ok(())
            }),
        )?;
    }
    Ok(())
}

/// Static mode still publishes the same catalog facts; source admission remains fail-fast.
pub(super) fn initialize_static(
    conn: &Connection,
    config: &Config,
    registry: &DataSourceRegistry,
) -> Result<()> {
    let state = storage::read_heads(conn)?;
    let mut publications = Vec::new();
    for definition in &config.datasources {
        let existing = state
            .sources
            .values()
            .find(|s| s.id == definition.id && !s.deleted);
        let incarnation = existing
            .map(|s| s.incarnation.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let previous =
            existing.and_then(|s| state.revision(&s.incarnation, s.desired_revision).ok());
        let revision = match previous {
            Some(p)
                if p.definition == *definition
                    && !(definition.enabled
                        && config
                            .management
                            .mysql_identity_policy
                            .resets(definition.kind)) =>
            {
                p.revision
            }
            Some(p) => p.revision + 1,
            None => 1,
        };
        let revision = SourceRevision {
            incarnation: incarnation.clone(),
            revision,
            definition: definition.clone(),
            bindings: definition
                .allowed_schemas
                .iter()
                .map(|s| SchemaBinding {
                    remote_schema: s.clone(),
                    enabled: true,
                })
                .collect(),
        };
        let generation = existing.map(|s| s.generation + 1).unwrap_or(1);
        let catalog = if definition.enabled {
            attach(conn, config, definition)?;
            let available = discover(conn, definition)?;
            let mut scanned = revision.clone();
            scanned
                .bindings
                .retain(|b| available.contains(&b.remote_schema));
            let mut catalog = capture(conn, &scanned)?;
            catalog.generation = generation;
            Some(catalog)
        } else {
            None
        };
        publications.push((revision, generation, catalog));
    }
    let registry_publications = publications.clone();
    storage::transaction(
        conn,
        Box::new(move |state| {
            for source in state.sources.values_mut() {
                source.deleted = true;
                source.status = SourceStatus::Disabled;
            }
            for (revision, generation, catalog) in publications {
                let d = &revision.definition;
                let source = ManagedSource {
                    id: d.id.clone(),
                    incarnation: revision.incarnation.clone(),
                    kind: d.kind,
                    catalog_alias: d.catalog_alias.clone(),
                    namespace: d.namespace.clone(),
                    desired_revision: revision.revision,
                    applied_revision: d.enabled.then_some(revision.revision),
                    desired_enabled: d.enabled,
                    status: if d.enabled {
                        SourceStatus::Active
                    } else {
                        SourceStatus::Disabled
                    },
                    generation,
                    deleted: false,
                    current_operation: None,
                    last_error: None,
                    catalog_snapshot: catalog.as_ref().map(|c| c.id.clone()),
                };
                state.sources.insert(source.incarnation.clone(), source);
                state.revisions.insert(revision.key(), revision);
                if let Some(catalog) = catalog {
                    state.catalogs.insert(catalog.id.clone(), catalog);
                }
            }
            state.prune_catalogs(3);
            Ok(())
        }),
    )?;
    for (revision, generation, _) in registry_publications {
        if revision.definition.enabled {
            registry.publish(
                revision.effective_definition(),
                revision.incarnation,
                revision.revision,
                generation,
            );
        }
    }
    Ok(())
}
