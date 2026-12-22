//! The HTTP client for renderers and the provisioning service.
//!
//! Over hyper itself, because reqwest adds an `Accept` header that cannot be taken out: what goes to
//! a renderer is exactly what the gateway wrote, plus the framing.

use std::{
    convert::Infallible,
    error::Error,
    future::poll_fn,
    io,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode, Uri, Version, response, uri::Scheme};
use http_body::Body;
use http_body_util::{BodyExt, combinators::BoxBody};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder, MaybeHttpsStream};
use hyper_util::{
    client::{
        legacy::{
            Client,
            connect::{HttpConnector, proxy::Tunnel},
        },
        proxy::matcher::Matcher,
    },
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use reports_core::BoxFuture;
use rustls::{ClientConfig, crypto::aws_lc_rs};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::net::TcpStream;
use tower_service::Service;

type BoxError = Box<dyn Error + Send + Sync>;

/// How long a connection may take to open, TLS handshake included.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client is reused before a new one, with new connections, replaces it.
pub const CLIENT_LIFETIME: Duration = Duration::from_mins(5);

/// How long a connection waits for another request.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_mins(1);

#[derive(Debug, Clone, Copy)]
pub struct HttpSettings {
    pub connect_timeout: Duration,
    pub lifetime: Duration,
}

impl Default for HttpSettings {
    fn default() -> Self {
        Self {
            connect_timeout: CONNECT_TIMEOUT,
            lifetime: CLIENT_LIFETIME,
        }
    }
}

/// A client that is replaced regularly, so that a long-lived gateway follows DNS changes; requests
/// in flight finish on the client they started with.
pub(crate) struct Renewed<C, E> {
    build: Box<dyn Fn() -> Result<C, E> + Send + Sync>,
    lifetime: Duration,
    current: Mutex<(Instant, C)>,
}

impl<C: Clone, E> Renewed<C, E> {
    pub(crate) fn new(
        lifetime: Duration,
        build: impl Fn() -> Result<C, E> + Send + Sync + 'static,
    ) -> Result<Self, E> {
        let current = Mutex::new((Instant::now(), build()?));
        Ok(Self {
            build: Box::new(build),
            lifetime,
            current,
        })
    }

    pub(crate) fn get(&self) -> C {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.0.elapsed() >= self.lifetime {
            // On a failure (the trust store cannot be read just now) the old client still works.
            if let Ok(client) = (self.build)() {
                current.1 = client;
            }
            current.0 = Instant::now();
        }
        current.1.clone()
    }
}

/// An HTTP/1.1 client that sends the headers it is given and nothing else but `Host` and the body's
/// framing. It follows no redirect (a credential header must never reach another host), keeps no
/// cookies, and decompresses nothing.
///
/// `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY` apply to `https` addresses. Plain `http`, for tests and
/// development, is always direct.
pub struct HttpClients(Renewed<Client<Connector, BoxBody<Bytes, Infallible>>, rustls::Error>);

impl HttpClients {
    pub fn new(settings: HttpSettings) -> Result<Self, rustls::Error> {
        Self::with_proxies(settings, Matcher::from_env())
    }

    fn with_proxies(settings: HttpSettings, proxies: Matcher) -> Result<Self, rustls::Error> {
        let proxies = Arc::new(proxies);
        Renewed::new(settings.lifetime, move || {
            let connector = Connector::new(settings.connect_timeout, proxies.clone())?;
            Ok(Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(IDLE_TIMEOUT)
                .build(connector))
        })
        .map(Self)
    }

    /// Sends a request and returns once the answer's headers arrive. Dropping the future, or the
    /// response before its end, closes the connection.
    pub async fn send<B>(
        &self,
        method: Method,
        url: &str,
        headers: HeaderMap,
        body: B,
    ) -> Result<HttpResponse, HttpError>
    where
        B: Body<Data = Bytes, Error = Infallible> + Send + Sync + 'static,
    {
        let uri: Uri = url.parse().map_err(|_| HttpError::UNKNOWN)?;
        let mut request = Request::new(BodyExt::boxed(body));
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        let response = self.0.get().request(request).await;
        let (head, body) = response
            .map_err(|error| HttpError::from_chain(&error, error.is_connect()))?
            .into_parts();
        Ok(HttpResponse { head, body })
    }
}

/// An answer whose body is still arriving.
#[derive(Debug)]
pub struct HttpResponse {
    head: response::Parts,
    body: Incoming,
}

impl HttpResponse {
    pub fn status(&self) -> StatusCode {
        self.head.status
    }

    pub fn version(&self) -> Version {
        self.head.version
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.head.headers
    }

    /// The body's declared length.
    pub fn content_length(&self) -> Option<u64> {
        self.body.size_hint().exact()
    }

    /// The body's next bytes, or `None` at its end. A body cut short is an error.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, HttpError> {
        while let Some(frame) = self.body.frame().await {
            let frame = frame.map_err(|error| HttpError::from_chain(&error, false))?;
            // Anything else is trailers.
            if let Ok(data) = frame.into_data() {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
}

/// Why a request got no answer, or an answer broke off, in .NET's `HttpRequestError` names. The
/// underlying error is left out, since its text could quote the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HttpError(&'static str);

impl HttpError {
    const UNKNOWN: Self = Self("Unknown");

    pub const fn reason(self) -> &'static str {
        self.0
    }

    fn from_chain(error: &(dyn Error + 'static), connecting: bool) -> Self {
        let mut source = Some(error);
        let (mut tls, mut dns, mut ended) = (false, false, false);
        while let Some(cause) = source {
            if cause.is::<ConnectTimedOut>() {
                return Self("ConnectTimeout");
            }
            if let Some(hyper) = cause.downcast_ref::<hyper::Error>() {
                ended |= hyper.is_incomplete_message() || hyper.is_closed() || hyper.is_canceled();
                if hyper.is_parse() {
                    return Self("InvalidResponse");
                }
            }
            if let Some(io) = cause.downcast_ref::<io::Error>() {
                tls |= is_tls(io);
                ended |= matches!(
                    io.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                );
            }
            dns |= cause.to_string().starts_with("dns error");
            source = cause.source();
        }
        Self(match (connecting, dns, tls, ended) {
            (true, true, _, _) => "NameResolutionError",
            (true, _, true, _) => "SecureConnectionError",
            (true, ..) => "ConnectionError",
            (false, _, _, true) => "ResponseEnded",
            _ => return Self::UNKNOWN,
        })
    }
}

/// Whether an I/O error is rustls's: of this kind, often wrapped in others. `source` skips what an
/// I/O error wraps, so it is looked through here.
fn is_tls(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData
        || error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<io::Error>())
            .is_some_and(is_tls)
}

#[derive(Debug, thiserror::Error)]
#[error("the connection did not open in time")]
struct ConnectTimedOut;

/// Opens connections, TLS handshake and proxy included, within the connect timeout.
#[derive(Clone)]
struct Connector {
    https: HttpsConnector<TcpConnector>,
    timeout: Duration,
}

impl Connector {
    fn new(timeout: Duration, proxies: Arc<Matcher>) -> Result<Self, rustls::Error> {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_platform_verifier()?
            .with_no_client_auth();
        Ok(Self {
            https: HttpsConnectorBuilder::new()
                .with_tls_config(tls)
                .https_or_http()
                .enable_http1()
                .wrap_connector(TcpConnector { tcp, proxies }),
            timeout,
        })
    }
}

impl Service<Uri> for Connector {
    type Response = MaybeHttpsStream<TokioIo<TcpStream>>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, address: Uri) -> Self::Future {
        let (mut https, timeout) = (self.https.clone(), self.timeout);
        Box::pin(async move {
            tokio::time::timeout(timeout, connect(&mut https, address))
                .await
                .unwrap_or_else(|_| Err(ConnectTimedOut.into()))
        })
    }
}

/// Opens the connection under TLS: to the address itself, or through the proxy for it.
#[derive(Clone)]
struct TcpConnector {
    tcp: HttpConnector,
    proxies: Arc<Matcher>,
}

impl Service<Uri> for TcpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, address: Uri) -> Self::Future {
        let proxy = if address.scheme() == Some(&Scheme::HTTPS) {
            self.proxies.intercept(&address)
        } else {
            None
        };
        let mut tcp = self.tcp.clone();
        Box::pin(async move {
            let Some(proxy) = proxy else {
                return connect(&mut tcp, address).await;
            };
            // The credentials for the renderer are safe inside the tunnel, so an http proxy will do.
            if proxy.uri().scheme() != Some(&Scheme::HTTP) {
                return Err("only http proxies are supported".into());
            }
            let mut tunnel = Tunnel::new(proxy.uri().clone(), tcp);
            if let Some(credentials) = proxy.basic_auth() {
                tunnel = tunnel.with_auth(credentials.clone());
            }
            connect(&mut tunnel, address).await
        })
    }
}

async fn connect<S>(connector: &mut S, address: Uri) -> Result<S::Response, BoxError>
where
    S: Service<Uri>,
    S::Error: Into<BoxError>,
{
    poll_fn(|context| connector.poll_ready(context))
        .await
        .map_err(Into::into)?;
    connector.call(address).await.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use http_body_util::Empty;

    use super::*;
    use crate::test_support::{FakeServer, closed_url};

    fn clients() -> HttpClients {
        HttpClients::new(HttpSettings::default()).unwrap()
    }

    async fn get(clients: &HttpClients, url: &str) -> Result<HttpResponse, HttpError> {
        let mut headers = HeaderMap::new();
        headers.insert("x-reports-api-key", "secret".parse().unwrap());
        clients.send(Method::GET, url, headers, Empty::new()).await
    }

    #[tokio::test]
    async fn only_the_given_headers_are_sent_and_answers_are_left_alone() {
        let elsewhere = FakeServer::answering("200 OK", &[], b"elsewhere").await;
        let location = elsewhere.url();
        let headers = [
            ("Location", location.as_str()),
            ("Content-Encoding", "gzip"),
            ("Set-Cookie", "a=b"),
        ];
        let server = FakeServer::answering("302 Found", &headers, b"not gzip").await;
        let clients = clients();
        for _ in 0..2 {
            let mut response = get(&clients, &server.url()).await.unwrap();
            assert_eq!(response.status(), 302);
            assert_eq!(response.content_length(), Some(8));
            assert_eq!(response.chunk().await.unwrap().unwrap(), "not gzip");
            assert_eq!(response.chunk().await, Ok(None));
        }
        assert!(elsewhere.requests().is_empty());
        for request in server.requests() {
            let mut names: Vec<_> = request.headers.iter().map(|(name, _)| &**name).collect();
            names.sort_unstable();
            assert_eq!(names, ["host", "x-reports-api-key"]);
        }
    }

    #[tokio::test]
    async fn a_client_is_replaced_after_its_lifetime() {
        let server = FakeServer::answering("200 OK", &[], b"ok").await;
        let clients = HttpClients::new(HttpSettings {
            lifetime: Duration::ZERO,
            ..HttpSettings::default()
        })
        .unwrap();
        for _ in 0..2 {
            let response = get(&clients, &server.url()).await.unwrap();
            assert_eq!(response.status(), 200);
        }
    }

    #[tokio::test]
    async fn https_goes_through_the_environments_proxy_without_the_credential() {
        let proxy = FakeServer::answering("403 Forbidden", &[], b"").await;
        let address = proxy.url().replace("http://", "http://user:pass@");
        let matcher = Matcher::builder().https(address).no("direct.test").build();
        let clients = HttpClients::with_proxies(HttpSettings::default(), matcher).unwrap();
        let refused = get(&clients, "https://renderer.test/convert").await;
        assert_eq!(refused.unwrap_err().reason(), "ConnectionError");
        let requests = proxy.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "CONNECT");
        assert_eq!(requests[0].path, "renderer.test:443");
        assert_eq!(
            requests[0].header("proxy-authorization"),
            Some("Basic dXNlcjpwYXNz")
        );
        assert_eq!(requests[0].header("x-reports-api-key"), None);

        // Plain http is direct.
        let server = FakeServer::answering("200 OK", &[], b"").await;
        assert!(get(&clients, &server.url()).await.is_ok());
        assert_eq!(proxy.requests().len(), 1);
    }

    #[tokio::test]
    async fn failures_are_named_without_the_address() {
        let clients = clients();
        let reason = async |url: String| get(&clients, &url).await.unwrap_err().reason();
        assert_eq!(reason(closed_url()).await, "ConnectionError");

        let silent = FakeServer::start(|_| async {}).await;
        assert_eq!(reason(silent.url()).await, "ResponseEnded");

        let garbage = FakeServer::start(|mut exchange| async move {
            exchange.send(b"SMTP ready\r\n\r\n").await;
        })
        .await;
        assert_eq!(reason(garbage.url()).await, "InvalidResponse");

        let cut = FakeServer::start(|mut exchange| async move {
            exchange
                .send(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort")
                .await;
        })
        .await;
        let mut response = get(&clients, &cut.url()).await.unwrap();
        assert_eq!(response.chunk().await.unwrap().unwrap(), "short");
        assert_eq!(
            response.chunk().await.unwrap_err().reason(),
            "ResponseEnded"
        );

        // Something other than TLS answers the handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::io::AsyncWriteExt::write_all(&mut stream, b"HTTP/1.1 400 Bad\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let url = format!("https://{address}");
        assert_eq!(reason(url).await, "SecureConnectionError");
    }
}
