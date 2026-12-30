use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use modorch::{prelude::*, *};
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpSocket;
use tokio_util::sync::CancellationToken;

/// Shared slot populated with FedEngine's Axum sub-router when hosted inside a unified gateway.
pub type ManagementRouterSlot = Arc<Mutex<Option<Router>>>;

#[derive(Default)]
pub struct ManagementListenerStatus {
    address: Mutex<Option<SocketAddr>>,
}
impl ManagementListenerStatus {
    /// Bound address, including during setup; use application health for readiness.
    pub fn address(&self) -> Option<SocketAddr> {
        *self.address.lock().unwrap()
    }
}
pub struct ManagementApiFactory {
    pub config: Arc<Config>,
    pub status: Arc<ManagementListenerStatus>,
}
/// Embedded variant of [`ManagementApiFactory`] that exports its Axum [`Router`] into `slot`
/// instead of binding a dedicated TCP listener.
pub struct EmbeddedManagementApiFactory {
    pub config: Arc<Config>,
    pub slot: ManagementRouterSlot,
}
struct ApiInitiator {
    config: Arc<Config>,
    status: Arc<ManagementListenerStatus>,
    socket: Option<TcpSocket>,
    stop: CancellationToken,
    registry: Option<ServiceHandle<modorch_fedengine_datasource::DataSourceRegistry>>,
}
struct EmbeddedApiInitiator {
    config: Arc<Config>,
    slot: ManagementRouterSlot,
    registry: Option<ServiceHandle<modorch_fedengine_datasource::DataSourceRegistry>>,
}
fn descriptor() -> ComponentDescriptor {
    let mut d = ComponentDescriptor::new(ComponentRef::initiator("management-api"));
    d.requires.extend([
        ComponentRef::initiator("datasource-registry"),
        ComponentRef::initiator("duckdb-runtime"),
    ]);
    d
}
impl InitiatorFactory for ManagementApiFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        descriptor()
    }
    fn create(&self, _: &ComponentConfig) -> FrameworkResult<Box<dyn Initiator>> {
        Ok(Box::new(ApiInitiator {
            config: self.config.clone(),
            status: self.status.clone(),
            socket: None,
            stop: CancellationToken::new(),
            registry: None,
        }))
    }
}
impl InitiatorFactory for EmbeddedManagementApiFactory {
    fn descriptor(&self) -> ComponentDescriptor {
        descriptor()
    }
    fn create(&self, _: &ComponentConfig) -> FrameworkResult<Box<dyn Initiator>> {
        Ok(Box::new(EmbeddedApiInitiator {
            config: self.config.clone(),
            slot: self.slot.clone(),
            registry: None,
        }))
    }
}
#[async_trait]
impl Lifecycle for ApiInitiator {
    async fn setup(&mut self, ctx: &SetupContext) -> FrameworkResult<()> {
        self.registry = Some(
            ctx.services
                .get(&ComponentRef::initiator("datasource-registry"), "registry")?,
        );
        let address: SocketAddr = self.config.management.listen.parse().map_err(|e| {
            FrameworkError::InvalidConfig(format!("invalid management address: {e}"))
        })?;
        let socket = if address.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot create management socket: {e}"))
        })?;
        socket.set_reuseaddr(true).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot configure management socket: {e}"))
        })?;
        socket.bind(address).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot bind management socket: {e}"))
        })?;
        *self.status.address.lock().unwrap() = Some(socket.local_addr().map_err(|_| {
            FrameworkError::InvalidConfig("cannot read management listener address".into())
        })?);
        self.socket = Some(socket);
        Ok(())
    }
    async fn begin_shutdown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        self.stop.cancel();
        Ok(())
    }
    async fn teardown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        self.socket.take();
        *self.status.address.lock().unwrap() = None;
        Ok(())
    }
}
#[derive(Clone)]
struct ApiState {
    config: Arc<Config>,
    hub: ExternalEventHub,
    timeout: Duration,
    browser: crate::browser::Browser,
}
fn build_router(state: ApiState, include_root_shell: bool) -> Router {
    let mut router = Router::new()
        .route("/manage/app.js", get(crate::web::javascript))
        .route(
            "/manage/organization.js",
            get(crate::web::organization_javascript),
        )
        .route("/manage/browser.js", get(crate::web::browser_javascript))
        .route(
            "/manage/navigator.js",
            get(crate::web::navigator_javascript),
        )
        .route("/manage/browser.css", get(crate::web::browser_stylesheet))
        .route("/api/v1/{*path}", any(dispatch))
        .layer(DefaultBodyLimit::max(65_536))
        .with_state(state);
    if include_root_shell {
        router = router
            .route("/", get(crate::web::index))
            .route("/manage", get(crate::web::index))
            .route("/manage/", get(crate::web::index))
            .route("/manage/style.css", get(crate::web::stylesheet));
    }
    router
}
#[async_trait]
impl Lifecycle for EmbeddedApiInitiator {
    async fn setup(&mut self, ctx: &SetupContext) -> FrameworkResult<()> {
        self.registry = Some(
            ctx.services
                .get(&ComponentRef::initiator("datasource-registry"), "registry")?,
        );
        Ok(())
    }
    async fn begin_shutdown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        *self.slot.lock().unwrap() = None;
        Ok(())
    }
    async fn teardown(&mut self, _: &ShutdownContext) -> FrameworkResult<()> {
        *self.slot.lock().unwrap() = None;
        Ok(())
    }
}
#[async_trait]
impl Initiator for EmbeddedApiInitiator {
    fn descriptor(&self) -> ComponentDescriptor {
        descriptor()
    }
    async fn activate_ingress(&mut self, ctx: &RuntimeContext) -> FrameworkResult<()> {
        let state = ApiState {
            config: self.config.clone(),
            browser: crate::browser::Browser::new(
                self.config.clone(),
                ctx.event_hub.external(),
                self.registry.clone().unwrap(),
                ctx.tasks.clone(),
            ),
            hub: ctx.event_hub.external(),
            timeout: Duration::from_millis(self.config.management.request_timeout_ms),
        };
        *self.slot.lock().unwrap() = Some(build_router(state, false));
        Ok(())
    }
}
#[async_trait]
impl Initiator for ApiInitiator {
    fn descriptor(&self) -> ComponentDescriptor {
        descriptor()
    }
    async fn activate_ingress(&mut self, ctx: &RuntimeContext) -> FrameworkResult<()> {
        let listener = self.socket.take().unwrap().listen(1024).map_err(|e| {
            FrameworkError::InvalidConfig(format!("cannot listen on management socket: {e}"))
        })?;
        let state = ApiState {
            config: self.config.clone(),
            browser: crate::browser::Browser::new(
                self.config.clone(),
                ctx.event_hub.external(),
                self.registry.clone().unwrap(),
                ctx.tasks.clone(),
            ),
            hub: ctx.event_hub.external(),
            timeout: Duration::from_millis(self.config.management.request_timeout_ms),
        };
        let router = build_router(state, true);
        let stop = self.stop.clone();
        ctx.tasks.spawn(move |shutdown| async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    tokio::select! { _ = stop.cancelled() => {}, _ = shutdown.cancelled() => {} }
                })
                .await
                .map_err(|_| {
                    FrameworkError::InvalidConfig("management HTTP server failed".into())
                })?;
            Ok(())
        })?;
        Ok(())
    }
}
async fn dispatch(
    State(state): State<ApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method != Method::GET && method != Method::HEAD && !crate::web::same_origin(&headers) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({"error":"cross-origin management writes are not allowed"})),
        )
            .into_response();
    }
    let parts: Vec<_> = uri
        .path()
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let (namespace, route) = match parse_api_route(&parts) {
        Ok(parsed) => parsed,
        Err(error) => return error_response(error),
    };
    if namespace.is_none() && method == Method::GET && route == ["plugins"] {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "plugins": modorch_fedengine_core::plugins::inspect_plugins(&state.config.duckdb)
            })),
        )
            .into_response();
    }
    if let ["browser", rest @ ..] = route {
        return match state
            .browser
            .route_in_namespace_with_timezone(&method, &uri, &headers, &body, namespace, rest)
            .await
        {
            Ok((value, Some(tz_display))) => {
                if let Ok(header_val) = HeaderValue::from_str(&tz_display) {
                    (
                        StatusCode::OK,
                        [(HeaderName::from_static("x-time-zone"), header_val)],
                        axum::Json(value),
                    )
                        .into_response()
                } else {
                    (StatusCode::OK, axum::Json(value)).into_response()
                }
            }
            Ok((value, None)) => (StatusCode::OK, axum::Json(value)).into_response(),
            Err((error, Some(tz_display))) => {
                let mut resp = error_response(error);
                if let Ok(header_val) = HeaderValue::from_str(&tz_display) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static("x-time-zone"), header_val);
                }
                resp
            }
            Err((error, None)) => error_response(error),
        };
    }
    let (request, writing) = match decode(&method, &uri, &headers, &body, namespace, route) {
        Ok(request) => request,
        Err(error) => return error_response(error),
    };
    let catalog = if let ManagementRequest::Catalog { id, .. } = &request {
        match axum::extract::Query::<CatalogParameters>::try_from_uri(&uri)
            .map_err(|_| EngineError::config("invalid catalog query parameters"))
            .and_then(|q| q.0.resolve(&id.0))
        {
            Ok(q) => Some((id.0.clone(), q)),
            Err(e) => return error_response(e),
        }
    } else {
        None
    };
    let hub_payload = request;
    let hub_options = modorch::MessageOptions {
        payload_bytes: Some(modorch_fedengine_core::HubPayloadBytes::hub_payload_bytes(
            &hub_payload,
        )),
        ..Default::default()
    };
    let ticket = match state.hub.request::<_, Result<ManagementReply>>(
        MANAGEMENT_TOPIC,
        Destination::Component(ComponentRef::module("source-manager")),
        hub_payload,
        hub_options,
    ) {
        Ok(ticket) => ticket,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"error":"management admission unavailable"})),
            )
                .into_response();
        }
    };
    match ticket.wait(state.timeout).await {
        Ok(result) => match result.as_ref() {
            Ok(ManagementReply::Catalog(page)) if catalog.is_some() => {
                let (id,q)=catalog.as_ref().unwrap();
                match q.response(id,page) {Ok(value)=>(StatusCode::OK,axum::Json(value)).into_response(),Err(e)=>error_response(e)}
            },
            Ok(reply) => (if writing { StatusCode::ACCEPTED } else { StatusCode::OK }, axum::Json(reply)).into_response(),
            Err(error) => error_response(error.clone()),
        },
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error":"request outcome is not confirmed; retry using the same Idempotency-Key or read the operation"}))).into_response(),
    }
}
fn error_response(error: EngineError) -> Response {
    let status = match error.sqlstate {
        "42501" => StatusCode::FORBIDDEN,
        "0A000" | "42601" | "57014" => StatusCode::BAD_REQUEST,
        "22023" => StatusCode::BAD_REQUEST,
        "42704" | "3D000" => StatusCode::NOT_FOUND,
        "40001" | "55000" | "55P03" => StatusCode::CONFLICT,
        "53300" | "54000" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let error_detail = modorch_fedengine_pg_compat::format_error_detail("http", &error);
    tracing::warn!(
        sqlstate = error.sqlstate,
        error_detail = %error_detail,
        message = %error.message,
        "http management error response"
    );
    (
        status,
        axum::Json(json!({
            "error": error.message,
            "code": error.sqlstate,
            "error_detail": error_detail,
        })),
    )
        .into_response()
}
use crate::pagination::{CatalogParameters, OperationParameters};
fn parse_api_route<'a>(parts: &'a [&'a str]) -> Result<(Option<&'a str>, &'a [&'a str])> {
    if parts.len() < 2 || parts[0] != "api" || parts[1] != "v1" {
        return Err(EngineError::new("42704", "management route does not exist"));
    }
    let rest = &parts[2..];
    if let ["namespaces", ns, tail @ ..] = rest {
        if !valid_tenant_namespace(ns) {
            return Err(EngineError::config("invalid tenant namespace"));
        }
        Ok((Some(*ns), tail))
    } else {
        Ok((None, rest))
    }
}
fn decode(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
    namespace: Option<&str>,
    route: &[&str],
) -> Result<(ManagementRequest, bool)> {
    let ns_owned = namespace.map(str::to_owned);
    if *method == Method::GET {
        let request = match route {
            ["discovery", id] => ManagementRequest::Discovery(DiscoveryRequest::Get {
                id: (*id).into(),
                namespace: ns_owned,
            }),
            ["principals"] => ManagementRequest::TenantPrincipals {
                namespace: ns_owned,
            },
            ["virtual-databases"] => ManagementRequest::VirtualDatabases {
                namespace: ns_owned,
            },
            ["virtual-databases", name] => ManagementRequest::VirtualDatabase {
                name: (*name).into(),
                namespace: ns_owned,
            },
            ["sources"] => ManagementRequest::List {
                namespace: ns_owned,
            },
            ["sources", id] => ManagementRequest::Get {
                id: DataSourceId((*id).into()),
                namespace: ns_owned,
            },
            ["operations"] => {
                let query = axum::extract::Query::<OperationParameters>::try_from_uri(uri)
                    .map_err(|_| EngineError::config("invalid operation query parameters"))?
                    .0;
                ManagementRequest::Operations {
                    offset: query.offset.unwrap_or(0),
                    limit: query.limit.unwrap_or(10),
                    search: query.search.unwrap_or_default(),
                    namespace: ns_owned,
                }
            }
            ["operations", id] => ManagementRequest::Operation {
                id: (*id).into(),
                namespace: ns_owned,
            },
            ["sources", id, "catalog"] => {
                let query = axum::extract::Query::<CatalogParameters>::try_from_uri(uri)
                    .map_err(|_| EngineError::config("invalid catalog query parameters"))?
                    .0
                    .resolve(id)?;
                ManagementRequest::Catalog {
                    object: query.object,
                    snapshot_id: query.snapshot_id,
                    id: DataSourceId((*id).into()),
                    schema: query.schema,
                    object_type: query.object_type,
                    offset: query.offset.unwrap_or(0),
                    limit: query.limit.unwrap_or(100),
                    namespace: ns_owned,
                }
            }
            _ => return Err(EngineError::new("42704", "management route does not exist")),
        };
        return Ok((request, false));
    }
    if let ["discovery", id] = route {
        uuid::Uuid::parse_str(id).map_err(|_| EngineError::config("invalid discovery id"))?;
        if method == Method::POST {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Start {
                issued_at: i64,
                connection: SourceConnection,
            }
            let mut start: Start = serde_json::from_slice(body)
                .map_err(|_| EngineError::config("invalid instance discovery request"))?;
            if let Some(ns) = namespace {
                if let Some(conn_ns) = &start.connection.namespace
                    && conn_ns != ns
                {
                    return Err(EngineError::config(
                        "discovery connection namespace does not match tenant route",
                    ));
                }
                start.connection.namespace = Some(ns.to_owned());
            }
            return Ok((
                ManagementRequest::Discovery(DiscoveryRequest::Start {
                    id: (*id).into(),
                    issued_at: start.issued_at,
                    connection: start.connection,
                    namespace: ns_owned,
                }),
                true,
            ));
        }
    }
    if let ["discovery", id, "cancel"] = route
        && method == Method::POST
    {
        return Ok((
            ManagementRequest::Discovery(DiscoveryRequest::Cancel {
                id: (*id).into(),
                namespace: ns_owned,
            }),
            true,
        ));
    }
    if let (Some(ns), ["principals", name]) = (namespace, route) {
        if *method == Method::PUT {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct PrincipalBody {
                password_secret_ref: String,
                #[serde(default)]
                actions: std::collections::BTreeSet<String>,
                #[serde(default = "principal_enabled_default")]
                enabled: bool,
            }
            fn principal_enabled_default() -> bool {
                true
            }
            let input: PrincipalBody = serde_json::from_slice(body)
                .map_err(|_| EngineError::config("invalid tenant principal request"))?;
            let principal = TenantPrincipal {
                name: (*name).into(),
                namespace: ns.into(),
                password_secret_ref: input.password_secret_ref,
                actions: input.actions,
                enabled: input.enabled,
            };
            principal.validate()?;
            return Ok((
                ManagementRequest::MutateTenantPrincipal {
                    mutation: TenantPrincipalMutation::Upsert { principal },
                },
                false,
            ));
        } else if *method == Method::DELETE {
            return Ok((
                ManagementRequest::MutateTenantPrincipal {
                    mutation: TenantPrincipalMutation::Delete {
                        namespace: ns.into(),
                        name: (*name).into(),
                    },
                },
                false,
            ));
        }
    }
    let key = headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| EngineError::config("Idempotency-Key header is required"))?
        .to_owned();
    let mut value: Value = serde_json::from_slice(body)
        .map_err(|_| EngineError::config("body must be a JSON object"))?;
    if route.first() == Some(&"virtual-databases") {
        let mutation = match (method.as_str(), route) {
            ("POST", ["virtual-databases"]) => {
                if let Some(ns) = namespace {
                    let object = value
                        .as_object_mut()
                        .ok_or_else(|| EngineError::config("body must be a JSON object"))?;
                    if object.contains_key("namespace")
                        && object.get("namespace").and_then(|v| v.as_str()) != Some(ns)
                    {
                        return Err(EngineError::config(
                            "virtual database namespace is supplied by the route",
                        ));
                    }
                    object.insert("namespace".into(), json!(ns));
                }
                VirtualDatabaseMutation::Create {
                    definition: serde_json::from_value(value)
                        .map_err(|_| EngineError::config("invalid virtual database definition"))?,
                }
            }
            (method, ["virtual-databases", name]) if method == "PUT" || method == "DELETE" => {
                let object = value
                    .as_object_mut()
                    .ok_or_else(|| EngineError::config("body must be a JSON object"))?;
                // Identity is supplied by the route, never by an untrusted body override.
                if object.contains_key("name") || object.contains_key("action") {
                    return Err(EngineError::config(
                        "name and action are supplied by the route",
                    ));
                }
                if method == "PUT"
                    && let Some(ns) = namespace
                    && let Some(def) = object.get_mut("definition").and_then(|v| v.as_object_mut())
                {
                    if def.contains_key("namespace")
                        && def.get("namespace").and_then(|v| v.as_str()) != Some(ns)
                    {
                        return Err(EngineError::config(
                            "virtual database namespace is supplied by the route",
                        ));
                    }
                    def.insert("namespace".into(), json!(ns));
                }
                object.insert("name".into(), json!(name));
                object.insert(
                    "action".into(),
                    json!(if method == "PUT" { "replace" } else { "delete" }),
                );
                serde_json::from_value(value).map_err(|_| {
                    EngineError::config("invalid virtual database mutation or target")
                })?
            }
            _ => return Err(EngineError::new("42704", "management route does not exist")),
        };
        return Ok((
            ManagementRequest::MutateVirtualDatabase {
                mutation,
                idempotency_key: key,
                namespace: ns_owned,
            },
            false,
        ));
    }
    let action = match (method.as_str(), route) {
        ("POST", ["sources"]) => {
            let mut definition: DataSourceDefinition = serde_json::from_value(value)
                .map_err(|_| EngineError::config("invalid source definition"))?;
            if let Some(ns) = namespace {
                if let Some(def_ns) = &definition.namespace
                    && def_ns != ns
                {
                    return Err(EngineError::config(
                        "source namespace does not match tenant route",
                    ));
                }
                definition.namespace = Some(ns.to_owned());
            }
            ManagementAction::Register { definition }
        }
        (method, ["sources", id]) if method == "PATCH" || method == "DELETE" => {
            let object = value
                .as_object_mut()
                .ok_or_else(|| EngineError::config("body must be a JSON object"))?;
            object.insert(
                "action".into(),
                json!(if method == "PATCH" { "patch" } else { "delete" }),
            );
            object.insert("id".into(), json!(id));
            serde_json::from_value(value)
                .map_err(|_| EngineError::config("invalid management action or target revision"))?
        }
        (method, ["sources", id, action])
            if (*action == "schemas" && method == "PUT")
                || (["apply", "disable", "refresh", "probe", "discover"].contains(action)
                    && method == "POST") =>
        {
            let object = value
                .as_object_mut()
                .ok_or_else(|| EngineError::config("body must be a JSON object"))?;
            if *action == "schemas" && !object.contains_key("default_schema") {
                return Err(EngineError::config(
                    "schemas requires default_schema, including null to clear it",
                ));
            }
            object.insert("action".into(), json!(action));
            object.insert("id".into(), json!(id));
            serde_json::from_value(value)
                .map_err(|_| EngineError::config("invalid management action or target revision"))?
        }
        _ => return Err(EngineError::new("42704", "management route does not exist")),
    };
    Ok((
        ManagementRequest::Submit {
            action,
            idempotency_key: key,
            namespace: ns_owned,
        },
        true,
    ))
}
