//! Routes and the request pipeline. Every request first gets its correlation ids (a valid
//! incoming `X-Request-Id` is kept, anything else replaced; the trace id of a valid `traceparent`
//! is kept, otherwise a new trace starts), then a bearer token is verified when present (an
//! invalid one is 401 at once, even on public paths), then everything but the documentation and
//! the health and metrics endpoints needs an authenticated caller. Responses carry `X-Request-Id`
//! and Spring Security's default headers; routing errors get Spring Boot's error body.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{MatchedPath, Path, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use tower_http::catch_panic::CatchPanicLayer;

use crate::app::App;
use crate::clock::format_error_timestamp;
use crate::correlation::{self, Correlation};
use crate::db;
use crate::error::{ApiError, SpringErrorMarker};
use crate::jwt::{self, Principal, ROLE_ADMIN, ROLE_CLIENT};
use crate::metrics::PoolSnapshot;
use crate::outbox::MAX_ATTEMPTS;
use crate::payments;
use crate::request;

const API_DOCS_JSON: &str = include_str!("../openapi/api-docs.json");
const API_DOCS_YAML: &str = include_str!("../openapi/api-docs.yaml");
const ACTUATOR_JSON: &str = "application/vnd.spring-boot.actuator.v3+json";

/// The caller of a request (`None`: anonymous, only on public paths).
#[derive(Clone, Debug)]
pub struct Caller(pub Option<Principal>);

/// The route template a request matched, copied into the response for metrics and the span name.
#[derive(Clone, Debug)]
struct Route(String);

pub fn router(app: Arc<App>) -> Router {
    let routes = Router::new()
        .route("/api/v1/payments", post(create_payment))
        .route("/api/v1/payments/{id}/3ds", post(three_ds))
        .route("/api/v1/payments/{id}", get(get_payment))
        .route("/api/v1/orders/{orderId}/payments", get(order_payments))
        .route("/api/v1/admin/payments", get(admin_payments))
        .route("/actuator", get(actuator_links))
        .route("/actuator/health", get(health))
        .route("/actuator/health/{*path}", get(health_group))
        .route("/actuator/prometheus", get(prometheus))
        .route("/v3/api-docs", get(api_docs_json))
        .route("/v3/api-docs.yaml", get(api_docs_yaml))
        .route_layer(middleware::from_fn(remember_route))
        .fallback(|| async { ApiError::Spring(StatusCode::NOT_FOUND) })
        .with_state(app.clone())
        // A panicking handler answers Spring's 500 (rendered by the pipeline, with the request
        // id and security headers) instead of dropping the connection.
        .layer(CatchPanicLayer::custom(panic_response));
    // The pipeline wraps the whole router: axum sets a 405's `Allow` header after route layers.
    // The outer catch covers a panic in the pipeline itself (bare 500).
    Router::new()
        .fallback_service(routes)
        .layer(middleware::from_fn_with_state(app, pipeline))
        .layer(CatchPanicLayer::custom(panic_response))
}

/// The panic itself is logged by the panic hook ([`crate::logging::install_panic_hook`]).
fn panic_response(_: Box<dyn std::any::Any + Send + 'static>) -> Response {
    ApiError::internal().into_response()
}

async fn remember_route(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let mut response = next.run(request).await;
    if let Some(route) = route {
        response.extensions_mut().insert(Route(route));
    }
    response
}

/// Paths Spring Security permits without authentication.
fn is_public(path: &str) -> bool {
    matches!(
        path,
        "/v3/api-docs" | "/v3/api-docs.yaml" | "/actuator/health" | "/actuator/prometheus"
    ) || path.starts_with("/v3/api-docs/")
        || path.starts_with("/actuator/health/")
}

async fn pipeline(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let headers = request.headers();
    let request_id =
        correlation::valid_request_id(header_str(headers, correlation::REQUEST_ID_HEADER))
            .unwrap_or_else(correlation::new_request_id);
    let incoming = header_str(headers, correlation::TRACEPARENT_HEADER).map(ToOwned::to_owned);
    let server = app.telemetry.server(
        &format!("http {}", method.to_lowercase()),
        incoming.as_deref(),
    );
    let (ids, mut span) = if let Some((mut ids, span)) = server {
        ids.request_id = Some(request_id.clone());
        (ids, Some(span))
    } else {
        let trace = correlation::parse_traceparent(incoming.as_deref())
            .map_or_else(correlation::new_trace_id, |parent| parent.trace_id);
        (
            Correlation::open(Some(request_id.clone()), Some(trace)),
            None,
        )
    };
    let token = jwt::extract_token(header_str(headers, "authorization")).map(ToOwned::to_owned);

    let mut response = correlation::scope(ids, async {
        let caller = match token {
            None => None,
            Some(token) => match app.tokens.authenticate(&token).await {
                Ok(principal) => Some(principal),
                Err(error) => return filter_error(error),
            },
        };
        if caller.is_none() && !is_public(&path) {
            return filter_error(ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized"));
        }
        request.extensions_mut().insert(Caller(caller));
        next.run(request).await
    })
    .await;

    let status = response.status();
    let route = response.extensions().get::<Route>().map(|r| r.0.clone());
    let marker = response.extensions().get::<SpringErrorMarker>().copied();
    // axum's own 405 (wrong method on a known path) has no body yet.
    let method_not_allowed = status == StatusCode::METHOD_NOT_ALLOWED
        && !response.headers().contains_key(header::CONTENT_TYPE);
    let route = if method_not_allowed { None } else { route };
    let routing_error = method_not_allowed
        || (route.is_none()
            && status == StatusCode::NOT_FOUND
            && !response.headers().contains_key(header::CONTENT_TYPE));
    if marker.is_some() || routing_error {
        response = spring_error(&response, &path);
    }
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        headers.insert(correlation::REQUEST_ID_HEADER, value);
    }
    security_headers(headers);

    let uri = route.clone().unwrap_or_else(|| {
        if status == StatusCode::NOT_FOUND {
            "NOT_FOUND"
        } else {
            "UNKNOWN"
        }
        .to_owned()
    });
    app.metrics
        .record_server(&method, &uri, status.as_u16(), started.elapsed());
    if let Some(span) = &mut span {
        if let Some(route) = &route {
            span.rename(format!("http {} {route}", method.to_lowercase()));
        }
        span.tag("http.request.method", &method)
            .tag("url.path", &path)
            .tag("http.response.status_code", status.as_u16());
        if status.is_server_error() {
            span.error(&status);
        }
    }
    response
}

/// An answer of the security filter chain, which Spring writes outside MVC with a charset.
fn filter_error(error: ApiError) -> Response {
    let mut response = error.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=UTF-8"),
    );
    response
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Spring Boot's `{timestamp, status, error, path}` body; a 405 lists the methods without HEAD.
fn spring_error(response: &Response, path: &str) -> Response {
    let status = response.status();
    let allow = response
        .headers()
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .map(|allow| {
            allow
                .split(',')
                .map(str::trim)
                .filter(|method| *method != "HEAD")
                .collect::<Vec<_>>()
                .join(",")
        });
    let accept = response.headers().get(header::ACCEPT).cloned();
    let body = json!({
        "timestamp": format_error_timestamp(&chrono::Utc::now()),
        "status": status.as_u16(),
        "error": status.canonical_reason().unwrap_or(""),
        "path": path,
    });
    let mut rendered = (status, Json(body)).into_response();
    if let Some(allow) = allow.and_then(|a| HeaderValue::from_str(&a).ok()) {
        rendered.headers_mut().insert(header::ALLOW, allow);
    }
    if let Some(accept) = accept {
        rendered.headers_mut().insert(header::ACCEPT, accept);
    }
    rendered
}

fn security_headers(headers: &mut HeaderMap) {
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-xss-protection", HeaderValue::from_static("0"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, max-age=0, must-revalidate"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
}

/// `@PreAuthorize`: checked after the arguments are bound, as Spring's method security is.
fn require(caller: &Caller, roles: &[&str]) -> Result<Principal, ApiError> {
    caller
        .0
        .clone()
        .filter(|principal| principal.has_any_role(roles))
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Access denied"))
}

async fn create_payment(
    State(app): State<Arc<App>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let key = header_str(&headers, "idempotency-key").map(ToOwned::to_owned);
    let body = request::json_body(&headers, &body)?;
    let create = request::create_payment(&body)?;
    let principal = require(&caller, &[ROLE_CLIENT, ROLE_ADMIN])?;
    let result = payments::create(&app, &principal, key.as_deref(), &create).await?;
    if result.replayed {
        let mut response = Json(result.payment).into_response();
        response
            .headers_mut()
            .insert("idempotent-replayed", HeaderValue::from_static("true"));
        Ok(response)
    } else {
        Ok((StatusCode::CREATED, Json(result.payment)).into_response())
    }
}

async fn three_ds(
    State(app): State<Arc<App>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let id = request::uuid_path(&id, "id")?;
    let body = request::json_body(&headers, &body)?;
    let code = request::three_ds_code(&body)?;
    let principal = require(&caller, &[ROLE_CLIENT, ROLE_ADMIN])?;
    Ok(Json(payments::complete_three_ds(&app, &principal, id, &code).await?).into_response())
}

async fn get_payment(
    State(app): State<Arc<App>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = request::uuid_path(&id, "id")?;
    let principal = require(&caller, &[ROLE_CLIENT, ROLE_ADMIN])?;
    Ok(Json(payments::get(&app, &principal, id).await?).into_response())
}

async fn order_payments(
    State(app): State<Arc<App>>,
    Extension(caller): Extension<Caller>,
    Path(order_id): Path<String>,
) -> Result<Response, ApiError> {
    let order_id = request::long_path(&order_id, "orderId")?;
    let principal = require(&caller, &[ROLE_CLIENT, ROLE_ADMIN])?;
    Ok(Json(payments::for_order(&app, &principal, order_id).await?).into_response())
}

async fn admin_payments(
    State(app): State<Arc<App>>,
    Extension(caller): Extension<Caller>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let query = request::admin_query(&pairs)?;
    require(&caller, &[ROLE_ADMIN])?;
    Ok(Json(payments::all(&app, query.status, query.page, query.size).await?).into_response())
}

fn actuator_response(status: StatusCode, headers: &HeaderMap, body: &Value) -> Response {
    let wants_json = header_str(headers, "accept")
        .is_some_and(|accept| accept.contains("application/json") && !accept.contains("actuator"));
    let content_type = if wants_json {
        "application/json"
    } else {
        ACTUATOR_JSON
    };
    (
        status,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response()
}

/// `/actuator/health`: UP when the database answers (Spring's datasource indicator), with the
/// probe groups listed and no details.
async fn health(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.expose_health {
        return ApiError::Spring(StatusCode::NOT_FOUND).into_response();
    }
    let up = database_up(&app).await;
    let (status, code) = if up {
        ("UP", StatusCode::OK)
    } else {
        ("DOWN", StatusCode::SERVICE_UNAVAILABLE)
    };
    actuator_response(
        code,
        &headers,
        &json!({"groups": ["liveness", "readiness"], "status": status}),
    )
}

async fn database_up(app: &App) -> bool {
    let check = async {
        let mut conn = app.pool.acquire().await?;
        sqlx::query("SELECT 1").execute(&mut *conn).await?;
        Ok::<_, sqlx::Error>(())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(3), check).await,
        Ok(Ok(()))
    )
}

/// The liveness and readiness probes: the process is up and serving.
async fn health_group(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !app.expose_health {
        return ApiError::Spring(StatusCode::NOT_FOUND).into_response();
    }
    if !matches!(path.as_str(), "liveness" | "readiness") {
        // Components are hidden (show-components never): Spring answers an empty 404.
        return (
            StatusCode::NOT_FOUND,
            Extension(Route("/actuator/health/{*path}".to_owned())),
        )
            .into_response();
    }
    actuator_response(StatusCode::OK, &headers, &json!({"status": "UP"}))
}

async fn prometheus(State(app): State<Arc<App>>) -> Response {
    if !app.expose_prometheus {
        return ApiError::Spring(StatusCode::NOT_FOUND).into_response();
    }
    let pending = async {
        let mut conn = app.pool.acquire().await.ok()?;
        db::count_pending_outbox(&mut conn, MAX_ATTEMPTS).await.ok()
    };
    let pending = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .ok()
        .flatten();
    let pool = PoolSnapshot {
        size: app.pool.size(),
        idle: u32::try_from(app.pool.num_idle()).unwrap_or(u32::MAX),
        max: app.pool_max,
        min: app.pool_min,
    };
    let body = app.metrics.render(pending, pool);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain;version=0.0.4;charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// `/actuator` (authenticated): links to the exposed endpoints, built from the request's host.
async fn actuator_links(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let base = format!(
        "http://{}/actuator",
        header_str(&headers, "host").unwrap_or("localhost:4004")
    );
    let link = |href: String, templated: bool| json!({"href": href, "templated": templated});
    let mut links = serde_json::Map::new();
    links.insert("self".into(), link(base.clone(), false));
    if app.expose_prometheus {
        links.insert(
            "prometheus".into(),
            link(format!("{base}/prometheus"), false),
        );
    }
    if app.expose_health {
        links.insert("health".into(), link(format!("{base}/health"), false));
        links.insert(
            "health-path".into(),
            link(format!("{base}/health/{{*path}}"), true),
        );
    }
    actuator_response(StatusCode::OK, &headers, &json!({"_links": links}))
}

async fn api_docs_json(headers: HeaderMap) -> Response {
    let body = API_DOCS_JSON.replacen("__SERVER_URL__", &server_base_url(&headers), 1);
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn api_docs_yaml(headers: HeaderMap) -> Response {
    let body = API_DOCS_YAML.replacen("__SERVER_URL__", &server_base_url(&headers), 1);
    (
        [(header::CONTENT_TYPE, "application/vnd.oai.openapi")],
        body,
    )
        .into_response()
}

/// The `OpenAPI` server URL from the gateway's `X-Forwarded-*` headers (`SpringDocProxyConfig`):
/// the port in the host wins over `X-Forwarded-Port`, and default ports are left out.
#[must_use]
pub fn server_base_url(headers: &HeaderMap) -> String {
    let first = |name: &str| {
        header_str(headers, name)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let scheme = first("x-forwarded-proto").unwrap_or("http");
    let Some(host_with_port) = first("x-forwarded-host").or_else(|| first("host")) else {
        return "http://localhost:4004".to_owned();
    };
    let (host, mut port) = if host_with_port.starts_with('[') {
        match host_with_port.find(']') {
            Some(closing) => {
                let port = host_with_port[closing..]
                    .find(':')
                    .map(|i| &host_with_port[closing + i + 1..])
                    .filter(|p| !p.is_empty());
                (&host_with_port[..=closing], port)
            }
            None => (host_with_port, None),
        }
    } else {
        match host_with_port.split_once(':') {
            Some((host, port)) => (host, Some(port).filter(|p| !p.is_empty())),
            None => (host_with_port, None),
        }
    };
    if port.is_none() {
        port = first("x-forwarded-port");
    }
    let default = |port: &str| {
        (scheme.eq_ignore_ascii_case("http") && port == "80")
            || (scheme.eq_ignore_ascii_case("https") && port == "443")
    };
    match port {
        Some(port) if !default(port) => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_handler_answers_a_spring_500() {
        use tower::ServiceExt;
        let router: Router = Router::new()
            .route(
                "/boom",
                get(|| async {
                    let fail = true;
                    assert!(!fail, "handler bug");
                    "unreachable"
                }),
            )
            .layer(CatchPanicLayer::custom(panic_response));
        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/boom")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.extensions().get::<SpringErrorMarker>().is_some());
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_production_gateway_advertises_https_without_the_default_port() {
        let h = headers(&[
            ("host", "awesome.byst.re"),
            ("x-forwarded-host", "awesome.byst.re"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-port", "443"),
        ]);
        assert_eq!(server_base_url(&h), "https://awesome.byst.re");
    }

    #[test]
    fn the_local_gateway_keeps_the_published_port() {
        let h = headers(&[
            ("x-forwarded-host", "localhost:8081"),
            ("x-forwarded-proto", "http"),
            ("x-forwarded-port", "80"),
        ]);
        assert_eq!(server_base_url(&h), "http://localhost:8081");
    }

    #[test]
    fn direct_calls_fall_back_to_the_host_and_ipv6_keeps_brackets() {
        assert_eq!(
            server_base_url(&headers(&[("host", "127.0.0.1:17005")])),
            "http://127.0.0.1:17005"
        );
        assert_eq!(
            server_base_url(&headers(&[("host", "[::1]:4004")])),
            "http://[::1]:4004"
        );
        assert_eq!(
            server_base_url(&headers(&[("host", "[::1]")])),
            "http://[::1]"
        );
    }

    #[test]
    fn documentation_health_and_metrics_are_public() {
        for path in [
            "/v3/api-docs",
            "/v3/api-docs.yaml",
            "/v3/api-docs/x",
            "/actuator/health",
            "/actuator/health/liveness",
            "/actuator/prometheus",
        ] {
            assert!(is_public(path), "{path}");
        }
        for path in [
            "/actuator",
            "/actuator/info",
            "/api/v1/payments",
            "/nope",
            "/internal/v1/payments/refunds",
        ] {
            assert!(!is_public(path), "{path}");
        }
    }
}
