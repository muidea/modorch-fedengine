//! Default-deny object authorization and versioned DDL capability decisions.
use modorch::{prelude::*, *};
use modorch_fedengine_core::*;
use modorch_fedengine_datasource::DataSourceRegistry;
use modorch_fedengine_ddl::{Analysis, Kind};
use std::sync::Arc;
pub const POLICY_TOPIC: &str = "policy/authorize/v1";

/// Describe the current database independently of its object's data privileges.
pub fn metadata_scope(
    config: &Config,
    principal: &str,
    database: &str,
    headers: impl Into<modorch_fedengine_contract::CatalogHeads>,
    effective: &[DataSourceDefinition],
) -> Result<modorch_fedengine_contract::MetadataScope> {
    session_metadata_scope(
        config,
        principal,
        &modorch_fedengine_contract::SessionContext {
            database: database.into(),
            ..Default::default()
        },
        headers,
        effective,
    )
}
/// Existing sessions retain CONNECT admission but must keep their original database identity.
pub fn session_metadata_scope(
    config: &Config,
    principal: &str,
    session: &modorch_fedengine_contract::SessionContext,
    headers: impl Into<modorch_fedengine_contract::CatalogHeads>,
    effective: &[DataSourceDefinition],
) -> Result<modorch_fedengine_contract::MetadataScope> {
    let database = session.database.as_str();
    use modorch_fedengine_contract::{MetadataScope, VisibleCatalog};
    let headers = headers.into();
    let is_static_user = config.users.iter().any(|u| u.name == principal);
    let tenant_principal = if is_static_user {
        None
    } else {
        headers
            .principals
            .iter()
            .find(|p| p.enabled && p.name == principal)
    };
    if !is_static_user && tenant_principal.is_none() {
        return Err(EngineError::denied("unknown principal"));
    }
    if effective
        .iter()
        .any(|d| (d.organization.is_some() || d.namespace.is_some()) && d.catalog_alias == database)
    {
        return Err(EngineError::new(
            "3D000",
            "internal execution catalog is not a connectable database",
        ));
    }
    let can_connect = |db: &VirtualDatabase| {
        db.config.owner == principal || db.config.connect.iter().any(|u| u == principal)
    };
    let visible_databases: Vec<VirtualDatabase> = if let Some(tp) = tenant_principal {
        headers
            .databases
            .iter()
            .filter(|d| d.config.namespace.as_deref() == Some(tp.namespace.as_str()))
            .cloned()
            .collect()
    } else {
        headers.databases.clone()
    };
    let virtual_database = visible_databases
        .iter()
        .find(|d| d.config.name == database)
        .cloned();
    if let Some(oid) = session.database_oid {
        let current = virtual_database.as_ref().map(|d| d.oid).or_else(|| {
            if tenant_principal.is_some() {
                None
            } else {
                headers
                    .sources
                    .iter()
                    .find(|h| !h.source.deleted && h.source.catalog_alias == database)
                    .and_then(|h| h.snapshot.as_ref())
                    .map(|s| s.database_oid)
            }
        });
        if current != Some(oid) {
            return Err(EngineError::new(
                "3D000",
                "connected database was removed or replaced; reconnect",
            ));
        }
    }
    if tenant_principal.is_some() && virtual_database.is_none() {
        return Err(EngineError::new(
            "3D000",
            format!("database {} does not exist", quote_identifier(database)),
        ));
    }
    if let Some(db) = &virtual_database {
        if session.database_oid.is_none() && !can_connect(db) {
            return Err(EngineError::denied("permission denied for database"));
        }
        if session.database_oid.is_none() && !db.config.allow_connections {
            return Err(EngineError::new(
                "55000",
                "database is not currently accepting connections",
            ));
        }
    }
    let mut catalogs = Vec::new();
    for header in &headers.sources {
        let source = &header.source;
        if source.deleted
            || !matches!(
                source.status,
                SourceStatus::Active | SourceStatus::MetadataStale
            )
        {
            continue;
        }
        if let Some(tp) = tenant_principal
            && source.namespace.as_deref() != Some(tp.namespace.as_str())
        {
            continue;
        }
        let Some(definition) = effective.iter().find(|d| d.id == source.id && d.enabled) else {
            continue;
        };
        let Some(snapshot) = &header.snapshot else {
            continue;
        };
        let grants: Vec<_> = if let Some(tp) = tenant_principal {
            if tp.actions.is_empty() {
                vec![]
            } else {
                vec![Grant {
                    principal: principal.into(),
                    source: source.id.clone(),
                    schema: "*".into(),
                    object: "*".into(),
                    actions: tp.actions.clone(),
                }]
            }
        } else {
            config
                .grants
                .iter()
                .filter(|g| {
                    g.principal == principal
                        && (g.source == source.id
                            || definition
                                .organization
                                .as_ref()
                                .is_some_and(|o| g.source == o.connection_id))
                        && (g.schema == "*" || definition.allowed_schemas.contains(&g.schema))
                })
                .cloned()
                .collect()
        };
        catalogs.push(VisibleCatalog {
            internal: definition.organization.is_some() || definition.namespace.is_some(),
            id: source.id.clone(),
            catalog: source.catalog_alias.clone(),
            snapshot_id: snapshot.id.clone(),
            database_oid: snapshot.database_oid,
            schemas: snapshot.schemas.clone(),
            default_schema: definition.default_schema.clone(),
            grants,
            stale: snapshot.stale || source.status == SourceStatus::MetadataStale,
            mapping: None,
        });
    }
    if let Some(db) = &virtual_database {
        let direct = catalogs.clone();
        for binding in &db.schemas {
            let Some(source) = direct.iter().find(|c| c.id == binding.config.source) else {
                continue;
            };
            let Some(snapshot_id) = &binding.snapshot_id else {
                continue;
            };
            if !source.schemas.contains(&binding.config.remote_schema) {
                continue;
            }
            let grants = source
                .grants
                .iter()
                .filter(|g| g.schema == "*" || g.schema == binding.config.remote_schema)
                .map(|g| {
                    let mut g = g.clone();
                    g.schema = binding.config.name.clone();
                    g
                })
                .collect::<Vec<_>>();
            catalogs.push(VisibleCatalog {
                internal: false,
                id: source.id.clone(),
                catalog: db.config.name.clone(),
                snapshot_id: snapshot_id.clone(),
                database_oid: db.oid,
                schemas: vec![binding.config.name.clone()],
                default_schema: String::new(),
                grants,
                stale: source.stale,
                mapping: Some(binding.config.clone()),
            });
        }
    } else if !catalogs.iter().any(|c| {
        c.catalog == database
            && (session.database_oid.is_some()
                || c.grants.iter().any(|g| g.actions.contains("SELECT")))
    }) {
        if let Some(h) = headers
            .sources
            .iter()
            .find(|h| !h.source.deleted && h.source.catalog_alias == database)
        {
            if !matches!(
                h.source.status,
                SourceStatus::Active | SourceStatus::MetadataStale
            ) {
                return Err(EngineError::new(
                    "55000",
                    "database is not currently accepting connections",
                ));
            }
            return Err(EngineError::denied("permission denied for database"));
        }
        return Err(EngineError::new(
            "3D000",
            format!("database {} does not exist", quote_identifier(database)),
        ));
    }
    catalogs.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.snapshot_id.cmp(&b.snapshot_id))
    });
    let visible_roles = tenant_principal.map(|tp| {
        let mut roles = vec!["fedengine_system".to_string()];
        roles.extend(
            headers
                .principals
                .iter()
                .filter(|p| p.namespace == tp.namespace)
                .map(|p| p.name.clone()),
        );
        roles
    });
    Ok(MetadataScope {
        database: database.into(),
        principal: principal.into(),
        catalogs,
        virtual_database,
        // pg_database describes the cluster (or tenant namespace for tenant principals); CONNECT is checked separately.
        databases: visible_databases,
        visible_roles,
    })
}
#[derive(Clone)]
pub struct Authorize {
    pub principal: String,
    pub analysis: Analysis,
}
pub fn authorize(config: &Config, request: &Authorize) -> Result<()> {
    authorize_with_principals(config, &[], request)
}
pub fn authorize_with_principals(
    config: &Config,
    principals: &[TenantPrincipal],
    request: &Authorize,
) -> Result<()> {
    let a = &request.analysis;
    let is_static_user = config.users.iter().any(|u| u.name == request.principal);
    let tenant_principal = if is_static_user {
        None
    } else {
        principals
            .iter()
            .find(|p| p.enabled && p.name == request.principal)
    };
    if !is_static_user && tenant_principal.is_none() {
        return Err(EngineError::denied("unknown principal"));
    }
    if a.kind != Kind::Query && !config.write_enabled {
        return Err(EngineError::new(
            "25006",
            "write operations are disabled; server is in read-only mode",
        ));
    }
    for object in &a.objects {
        let source = config
            .datasources
            .iter()
            .find(|s| s.id == object.source && s.enabled)
            .ok_or_else(|| EngineError::denied("disabled source"))?;
        if let Some(tp) = tenant_principal
            && source.namespace.as_deref() != Some(tp.namespace.as_str())
        {
            return Err(EngineError::denied("object is outside tenant namespace"));
        }
        if a.kind != Kind::Query && source.kind == DataSourceKind::Starrocks {
            return Err(EngineError::unsupported(
                "StarRocks data sources are read-only; writes and DDL are not enabled",
            ));
        }
        if a.kind != Kind::Query && source.read_only {
            return Err(EngineError::new("25006", "data source is read-only"));
        }
        let action = if a.kind == Kind::Query
            || (a.kind == Kind::Ddl && a.primary.as_ref().is_some_and(|p| p != object))
        {
            "SELECT"
        } else {
            &a.action
        };
        let allowed = if let Some(tp) = tenant_principal {
            tp.actions.contains(action)
        } else {
            config.grants.iter().any(|g| {
                g.principal == request.principal
                    && (g.source == object.source
                        || source
                            .organization
                            .as_ref()
                            .is_some_and(|o| g.source == o.connection_id))
                    && (g.schema == "*" || g.schema == object.schema)
                    && (g.object == "*" || g.object == object.name)
                    && g.actions.contains(action)
            })
        };
        if !allowed {
            return Err(EngineError::denied("object action is not granted"));
        }
    }
    if a.kind == Kind::Ddl {
        if !config.ddl.enabled {
            return Err(EngineError::new("25006", "DDL operations are disabled"));
        }
        if a.sources.len() != 1 {
            return Err(EngineError::denied("DDL requires a single data source"));
        }
        let source = &a.sources.iter().next().unwrap();
        let s = config
            .datasources
            .iter()
            .find(|s| &s.id == *source)
            .unwrap();
        if !s.ddl_enabled {
            return Err(EngineError::new("25006", "source does not allow DDL"));
        }
        if a.action == "DROP_SCHEMA" && !config.ddl.allow_drop_schema {
            return Err(EngineError::denied("DROP SCHEMA is disabled"));
        }
        let capability = config.capabilities.iter().find(|c| &c.source == *source);
        if !capability.is_some_and(|c| {
            c.operations.contains(&a.action) && c.operations.contains(&a.capability)
        }) {
            return Err(EngineError::unsupported(
                "DDL operation has no verified version capability record",
            ));
        }
        if a.index.is_some() && !capability.unwrap().index_adapter {
            return Err(EngineError::unsupported(
                "remote index adapter has not been verified",
            ));
        }
    }
    Ok(())
}
pub struct PolicyFactory {
    pub config: Arc<Config>,
}
struct PolicyModule {
    config: Arc<Config>,
    registry: Option<ServiceHandle<DataSourceRegistry>>,
    storage: Option<ServiceHandle<modorch_fedengine_contract::ManagementStorage>>,
}
impl ModuleFactory for PolicyFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        let mut d = ComponentDescriptor::new(ComponentRef::module("policy-manager"));
        d.requires.extend([
            ComponentRef::initiator("datasource-registry"),
            ComponentRef::initiator("duckdb-instance"),
        ]);
        d
    }
    fn create(&self, _: &ComponentConfig) -> FrameworkResult<Box<dyn Module>> {
        Ok(Box::new(PolicyModule {
            config: self.config.clone(),
            registry: None,
            storage: None,
        }))
    }
}
#[async_trait]
impl Lifecycle for PolicyModule {
    async fn setup(&mut self, ctx: &SetupContext) -> FrameworkResult<()> {
        self.registry = Some(
            ctx.services
                .get(&ComponentRef::initiator("datasource-registry"), "registry")?,
        );
        self.storage = Some(
            ctx.services
                .get(&ComponentRef::initiator("duckdb-instance"), "storage")?,
        );
        Ok(())
    }
}
impl Module for PolicyModule {
    fn descriptor(&self) -> ComponentDescriptor {
        PolicyFactory {
            config: self.config.clone(),
        }
        .descriptor()
    }
    fn handlers(&mut self) -> FrameworkResult<Option<HandlerRegistration>> {
        Ok(Some(HandlerRegistration::Serial {
            handler: Box::new(PolicyHandler {
                config: self.config.clone(),
                registry: self.registry.clone().unwrap(),
                storage: self.storage.clone().unwrap(),
            }),
            subscriptions: vec![SubscriptionSpec::new(
                20,
                self.descriptor().component(),
                POLICY_TOPIC,
            )],
        }))
    }
}
struct PolicyHandler {
    config: Arc<Config>,
    registry: ServiceHandle<DataSourceRegistry>,
    storage: ServiceHandle<modorch_fedengine_contract::ManagementStorage>,
}
#[async_trait]
impl SerialHandler for PolicyHandler {
    async fn handle(
        &mut self,
        _: &HandlerContext,
        message: MessageEnvelope,
    ) -> FrameworkResult<HandlerReply> {
        let r = message.payload::<Authorize>()?;
        let mut effective = (*self.config).clone();
        effective.datasources = self.registry.acquire()?.definitions();
        let principals = if self.config.management.enabled {
            match self.storage.acquire()?.port.catalog_headers().await {
                Ok(heads) => heads.principals,
                Err(error) => return Ok(Arc::new(Err::<(), EngineError>(error))),
            }
        } else {
            vec![]
        };
        Ok(Arc::new(authorize_with_principals(
            &effective,
            &principals,
            &r,
        )))
    }
}

impl HubPayloadBytes for Authorize {
    fn hub_payload_bytes(&self) -> usize {
        let a = &self.analysis;
        let object = |v: &modorch_fedengine_ddl::ObjectRef| {
            128usize
                .saturating_add(v.source.0.len())
                .saturating_add(v.catalog.len())
                .saturating_add(v.schema.len())
                .saturating_add(v.name.len())
        };
        let n = [
            self.principal.len(),
            a.sql.len(),
            a.action.len(),
            a.capability.len(),
            a.command.len(),
        ]
        .into_iter()
        .fold(512usize, usize::saturating_add);
        let n = a.objects.iter().fold(n, |n, v| n.saturating_add(object(v)));
        let n = a
            .sources
            .iter()
            .fold(n, |n, v| n.saturating_add(v.0.len()).saturating_add(32));
        let n = a
            .primary
            .as_ref()
            .map_or(n, |v| n.saturating_add(object(v)));
        a.index.as_ref().map_or(n, |v| {
            v.columns.iter().fold(
                n.saturating_add(object(&v.table))
                    .saturating_add(v.name.len()),
                |n, c| n.saturating_add(c.len()).saturating_add(32),
            )
        })
    }
}
