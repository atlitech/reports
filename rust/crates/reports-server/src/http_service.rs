//! What happens to every request before its endpoint: Kestrel's limits on the head, host names,
//! ASP.NET Core's reading of paths, and routing.

use std::{borrow::Cow, convert::Infallible, sync::Arc};

use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State},
    response::Response,
    routing::any,
};
use http::{HeaderValue, Method, StatusCode, Uri, header, request::Parts, uri::PathAndQuery};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reports_core::problem::Problem;
use tower_service::Service as _;

use crate::{
    app::App,
    connection::ConnectionState,
    convert, health, problems,
    security::{Denied, Permission},
};

const CONVERT: &str = "/convert";
const LIVE: &str = "/health/live";
const READY: &str = "/health/ready";
const DETAILS: &str = "/health/details";
const OPENAPI: &str = "/openapi/";
const TENANTS: &str = "/tenants/";

/// The application as hyper calls it, once per request.
#[derive(Clone)]
pub(crate) struct HttpService {
    app: Arc<App>,
    router: Router,
}

impl HttpService {
    pub(crate) fn new(app: Arc<App>) -> Self {
        let mut router = Router::new()
            .route(CONVERT, any(convert::handle))
            .route(LIVE, any(async || health::live()))
            .route(
                READY,
                any(async |State(app): State<Arc<App>>| health::ready(&app.health, false).await),
            )
            .route(DETAILS, any(details))
            .route("/openapi/{file}", any(openapi));
        if app
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.has_tenant_endpoints())
        {
            router = router.route("/tenants/{tenant}", any(delete_tenant));
        }
        let router = router
            .fallback(async |request: Request| {
                let trace = problems::trace_id(request.extensions(), request.headers());
                problems::respond(Problem::new(404), &trace)
            })
            .with_state(Arc::clone(&app));
        Self { app, router }
    }

    pub(crate) fn call(
        &self,
        request: Request<hyper::body::Incoming>,
        connection: Arc<ConnectionState>,
    ) -> impl Future<Output = Result<Response, Infallible>> + Send + use<> {
        let app = Arc::clone(&self.app);
        let mut router = self.router.clone();
        async move {
            connection.request_started(&request);
            if let Some(refusal) = app.refuse_head(&request) {
                connection.request_finished();
                return Ok(refusal);
            }
            let mut request = request.map(Body::new);
            canonicalize(&mut request);
            // A streaming response finishes the request itself.
            let finished = Arc::clone(&connection);
            request.extensions_mut().insert(connection);
            let response = match &app.telemetry {
                None => router.call(request).await,
                Some(telemetry) => {
                    telemetry
                        .observe(request, |request| router.call(request))
                        .await
                }
            };
            if !finished.is_streaming() {
                finished.request_finished();
            }
            response
        }
    }
}

impl App {
    fn refuse_head(&self, request: &Request<hyper::body::Incoming>) -> Option<Response> {
        let line = request.method().as_str().len()
            + request
                .uri()
                .path_and_query()
                .map_or(0, |path| path.as_str().len())
            + " HTTP/1.1 \r\n".len();
        if line > self.limits.max_request_line_size {
            return Some(bare(StatusCode::URI_TOO_LONG));
        }
        let headers: usize = request
            .headers()
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len() + ": \r\n".len())
            .sum();
        if headers > self.limits.max_request_headers_total_size {
            return Some(bare(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE));
        }
        let mut hosts = request.headers().get_all(header::HOST).iter();
        let host = hosts.next();
        if hosts.next().is_some()
            || (host.is_none() && request.version() == http::Version::HTTP_11)
            || host.is_some_and(|host| !valid_host(host))
        {
            return Some(bare(StatusCode::BAD_REQUEST));
        }
        if let Some(allowed) = &self.allowed_hosts
            && !allowed.contains(host.and_then(|host| host.to_str().ok()).unwrap_or_default())
        {
            const PAGE: &str = "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01//EN\"\"http://www.w3.org/TR/html4/strict.dtd\">\r\n<HTML><HEAD><TITLE>Bad Request</TITLE>\r\n<META HTTP-EQUIV=\"Content-Type\" Content=\"text/html; charset=us-ascii\"></ HEAD >\r\n<BODY><h2>Bad Request - Invalid Hostname</h2>\r\n<hr><p>HTTP Error 400. The request hostname is invalid.</p>\r\n</BODY></HTML>";
            let mut response = Response::new(Body::from(PAGE));
            *response.status_mut() = StatusCode::BAD_REQUEST;
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            return Some(response);
        }
        None
    }

    pub(crate) fn denied(&self, denied: &Denied, parts: &Parts) -> Response {
        let trace = problems::trace_id(&parts.extensions, &parts.headers);
        match denied {
            Denied::Forbidden(_) => problems::respond(Problem::new(403), &trace),
            Denied::Unauthorized => {
                let mut response = problems::respond(Problem::new(401), &trace);
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, self.security.challenge());
                response
            }
        }
    }

    pub(crate) fn method_not_allowed(parts: &Parts, allowed: &'static str) -> Response {
        let trace = problems::trace_id(&parts.extensions, &parts.headers);
        let mut response = problems::respond(Problem::new(405), &trace);
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static(allowed));
        response
    }
}

fn valid_host(host: &HeaderValue) -> bool {
    host.as_bytes()
        .iter()
        .all(|byte| byte.is_ascii_graphic() && !b"/\\@?#\"<>^`{|}".contains(byte))
}

/// A response Kestrel gives before the application: no body, and the connection closes.
fn bare(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

async fn details(State(app): State<Arc<App>>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    match app
        .security
        .authorize(&parts.headers, Permission::Diagnostics)
        .await
    {
        Ok(_) => health::ready(&app.health, true).await,
        Err(denied) => app.denied(&denied, &parts),
    }
}

async fn openapi(
    State(app): State<Arc<App>>,
    Path(file): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    let Some(name) = strip_suffix_ignore_case(&file, ".json").filter(|name| !name.is_empty())
    else {
        let trace = problems::trace_id(&parts.extensions, &parts.headers);
        return problems::respond(Problem::new(404), &trace);
    };
    if parts.method != Method::GET {
        return App::method_not_allowed(&parts, "GET");
    }
    if let Err(denied) = app
        .security
        .authorize(&parts.headers, Permission::Diagnostics)
        .await
    {
        return app.denied(&denied, &parts);
    }
    let (status, content_type, body) = if name.eq_ignore_ascii_case("v1") {
        let host = parts
            .headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok());
        (
            StatusCode::OK,
            "application/json;charset=utf-8",
            Body::from(app.openapi.render(host.unwrap_or_default())),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            "text/plain;charset=utf-8",
            Body::from(format!(
                "No OpenAPI document with the name '{name}' was found."
            )),
        )
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

async fn delete_tenant(
    State(app): State<Arc<App>>,
    Path(tenant): Path<String>,
    request: Request,
) -> Response {
    let (mut parts, _) = request.into_parts();
    if parts.method != Method::DELETE {
        return App::method_not_allowed(&parts, "DELETE");
    }
    let caller = match app
        .security
        .authorize(&parts.headers, Permission::Tenants)
        .await
    {
        Ok(caller) => caller,
        Err(denied) => return app.denied(&denied, &parts),
    };
    let trace = problems::trace_id(&parts.extensions, &parts.headers);
    let Some(gateway) = &app.gateway else {
        return problems::respond(Problem::new(404), &trace);
    };
    parts.extensions.insert(trace);
    parts.extensions.insert(caller);
    gateway.delete_tenant(&tenant, &parts).await.map(Body::from)
}

/// Rewrites the request to the spelling the router knows. ASP.NET Core decodes paths, resolves
/// dot segments, and matches routes and methods in any letter case, with one slash more at the end.
fn canonicalize(request: &mut Request) {
    if let Some(method) = standard_method(request.method()) {
        *request.method_mut() = method;
    }
    let path = request.uri().path();
    if let Cow::Owned(canonical) = canonical_path(path)
        && let Ok(path) = PathAndQuery::try_from(match request.uri().query() {
            None => canonical,
            Some(query) => format!("{canonical}?{query}"),
        })
    {
        let mut parts = std::mem::take(request.uri_mut()).into_parts();
        parts.path_and_query = Some(path);
        *request.uri_mut() = Uri::from_parts(parts).unwrap_or_default();
    }
}

/// The standard method that `method` spells in another letter case.
fn standard_method(method: &Method) -> Option<Method> {
    let known = [Method::GET, Method::POST, Method::DELETE, Method::HEAD];
    known
        .into_iter()
        .find(|known| known != method && known.as_str().eq_ignore_ascii_case(method.as_str()))
}

fn canonical_path(path: &str) -> Cow<'_, str> {
    const STATIC: [&str; 4] = [CONVERT, LIVE, READY, DETAILS];
    /// Everything a path segment cannot hold as it is, and more.
    const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    if STATIC.contains(&path) {
        return Cow::Borrowed(path);
    }
    let decoded = resolve_dots(&decode(path));
    let trimmed = decoded.strip_suffix('/').unwrap_or(&decoded);
    if let Some(route) = STATIC
        .into_iter()
        .find(|route| route.eq_ignore_ascii_case(trimmed))
    {
        return Cow::Owned(route.to_owned());
    }
    for prefix in [OPENAPI, TENANTS] {
        if let Some(start) = trimmed.get(..prefix.len())
            && start.eq_ignore_ascii_case(prefix)
            && let segment = &trimmed[prefix.len()..]
            && !segment.is_empty()
            && !segment.contains('/')
        {
            return Cow::Owned(format!("{prefix}{}", utf8_percent_encode(segment, SEGMENT)));
        }
    }
    Cow::Borrowed(path)
}

/// Decodes escapes, except those of a slash, which would add a segment.
fn decode(path: &str) -> String {
    if !path.contains('%') {
        return path.to_owned();
    }
    let kept = path.replace("%2F", "%252F").replace("%2f", "%252f");
    percent_encoding::percent_decode_str(&kept)
        .decode_utf8()
        .map_or_else(|_| path.to_owned(), Cow::into_owned)
}

fn resolve_dots(path: &str) -> String {
    if !path.contains("/.") {
        return path.to_owned();
    }
    let mut segments: Vec<&str> = Vec::new();
    let mut directory = false;
    for segment in path.split('/').skip(1) {
        directory = matches!(segment, "." | "..");
        match segment {
            "." => {}
            ".." => drop(segments.pop()),
            _ => segments.push(segment),
        }
    }
    if directory {
        segments.push("");
    }
    format!("/{}", segments.join("/"))
}

fn strip_suffix_ignore_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let start = text.len().checked_sub(suffix.len())?;
    let end = text.get(start..)?;
    end.eq_ignore_ascii_case(suffix).then(|| &text[..start])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checked against the .NET server.
    #[test]
    fn paths_are_read_as_aspnet_core_reads_them() {
        for (path, canonical) in [
            ("/convert", "/convert"),
            ("/CONVERT/", "/convert"),
            ("/%68ealth/live", "/health/live"),
            ("/x/../health/live", "/health/live"),
            ("/health/./live", "/health/live"),
            ("/OpenApi/V1.JSON", "/openapi/V1.JSON"),
            ("/Tenants/a%20b/", "/tenants/a%20b"),
            ("/health%2Flive", "/health%2Flive"),
            ("//health/live", "//health/live"),
            ("/health/live//", "/health/live//"),
            ("/tenants/", "/tenants/"),
            ("/tenants/a/b", "/tenants/a/b"),
            ("/", "/"),
            ("*", "*"),
        ] {
            assert_eq!(canonical_path(path), canonical, "{path}");
        }
        assert_eq!(
            standard_method(&Method::from_bytes(b"post").unwrap()),
            Some(Method::POST)
        );
        assert_eq!(standard_method(&Method::POST), None);
    }
}
