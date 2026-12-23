use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    pin::pin,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicI32, AtomicI64, Ordering},
    },
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use http::{
    Method, Request, Response, Uri,
    header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION},
};
use http_body_util::{BodyExt, Empty};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{
        Client,
        connect::{HttpConnector, dns::Name},
    },
    rt::TokioExecutor,
};
use rustls::{ClientConfig, crypto::aws_lc_rs};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::{sync::Semaphore, time::timeout};
use tower_http::decompression::{Decompression, DecompressionBody};
use tower_service::Service;
use url::{Host, Url};

use super::policy::{AssetPolicy, is_public_address, web_origin};
use crate::NetworkOptions;

const MAX_REDIRECTS: usize = 5;
const MAX_CONNECTIONS_PER_ORIGIN: usize = 4;
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Every reason not to supply an asset. None is reported: the conversion fails with the network
/// policy's message, which quotes no URL.
pub(super) struct Denied;

/// An asset the broker fetched.
pub(super) struct Asset {
    pub(super) content_type: String,
    pub(super) body: Bytes,
}

/// Fetches allowlisted public assets for one conversion, outside Chromium. Connections go to the
/// addresses that were checked, without a second DNS lookup, and carry no cookies, credentials, or
/// ambient proxy settings.
pub(super) struct AssetBroker {
    options: NetworkOptions,
    policy: Arc<AssetPolicy>,
    /// With a connection pool of its own, so no connection outlives the conversion. `None` if the
    /// platform's TLS configuration could not be read; every fetch is denied then.
    client: LazyLock<Option<HttpClient>, Box<dyn FnOnce() -> Option<HttpClient> + Send>>,
    rules: AddressRules,
    requests: AtomicI32,
    bytes: AtomicI64,
    connections: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl AssetBroker {
    pub(super) fn new(options: NetworkOptions, policy: Arc<AssetPolicy>) -> Self {
        Self::with_rules(
            options,
            policy,
            AddressRules {
                lookup: |host| Box::pin(look_up(host)),
                permits: is_public_address,
            },
        )
    }

    fn with_rules(options: NetworkOptions, policy: Arc<AssetPolicy>, rules: AddressRules) -> Self {
        Self {
            options,
            policy,
            client: LazyLock::new(Box::new(move || client(rules))),
            rules,
            requests: AtomicI32::new(0),
            bytes: AtomicI64::new(0),
            connections: Mutex::default(),
        }
    }

    /// Whether [`Self::fetch`] could supply the asset. Decided without I/O, so the caller can deny a
    /// request before it handles the next message from the browser.
    pub(super) fn may_fetch(&self, url: &Url, method: &str) -> bool {
        matches!(method, "GET" | "HEAD") && self.policy.allows(url)
    }

    pub(super) async fn fetch(&self, url: Url, method: &str) -> Result<Asset, Denied> {
        let method = match method {
            "GET" => Method::GET,
            "HEAD" => Method::HEAD,
            _ => return Err(Denied),
        };
        let fetch = self.follow(url, &method);
        match self.options.request_timeout.limit() {
            Some(limit) => timeout(limit, fetch).await.map_err(|_| Denied)?,
            None => fetch.await,
        }
    }

    async fn follow(&self, mut url: Url, method: &Method) -> Result<Asset, Denied> {
        for _ in 0..=MAX_REDIRECTS {
            if !self.policy.allows(&url)
                || self.requests.fetch_add(1, Ordering::Relaxed) >= self.options.max_requests
            {
                return Err(Denied);
            }
            let connections = self.connections(&url);
            let _connection = connections.acquire().await.map_err(|_| Denied)?;
            let response = self.send(&url, method).await?;
            match response.status().as_u16() {
                301 | 302 | 303 | 307 | 308 => {
                    let location = response.headers().get(LOCATION).ok_or(Denied)?;
                    let location = location.to_str().map_err(|_| Denied)?;
                    url = url.join(location).map_err(|_| Denied)?;
                }
                200..=299 => return self.read(response).await,
                _ => return Err(Denied),
            }
        }
        Err(Denied)
    }

    async fn send(&self, url: &Url, method: &Method) -> Result<HttpResponse, Denied> {
        // The client asks its resolver only about names, so check addresses here.
        if let Some(address) = url.host_str().and_then(literal_address)
            && !(self.rules.permits)(address)
        {
            return Err(Denied);
        }
        let mut client = self.client.clone().ok_or(Denied)?;
        // The client adds Host and Accept-Encoding. Nothing else identifies the browser, the
        // document, or this server.
        let request = Request::builder()
            .method(method)
            .uri(Uri::try_from(url.as_str()).map_err(|_| Denied)?)
            .body(Empty::new())
            .map_err(|_| Denied)?;
        client.call(request).await.map_err(|_| Denied)
    }

    async fn read(&self, response: HttpResponse) -> Result<Asset, Denied> {
        let limit = u64::try_from(self.options.max_response_bytes).unwrap_or(0);
        let header = |name| response.headers().get(name)?.to_str().ok();
        // Absent when the body is compressed: only decoded bytes count.
        let length = header(CONTENT_LENGTH).and_then(|length| length.parse::<u64>().ok());
        if length.is_some_and(|length| length > limit) {
            return Err(Denied);
        }
        let content_type = header(CONTENT_TYPE)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let mut content = pin!(response.into_body());
        let mut body = BytesMut::new();
        while let Some(frame) = content.frame().await {
            let Ok(chunk) = frame.map_err(|_| Denied)?.into_data() else {
                continue;
            };
            let length = i64::try_from(chunk.len()).unwrap_or(i64::MAX);
            let total = self.bytes.fetch_add(length, Ordering::Relaxed) + length;
            if (body.len() + chunk.len()) as u64 > limit
                || total > self.options.max_total_response_bytes
            {
                return Err(Denied);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Asset {
            content_type,
            body: body.freeze(),
        })
    }

    fn connections(&self, url: &Url) -> Arc<Semaphore> {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let origin = connections
            .entry(web_origin(url))
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_CONNECTIONS_PER_ORIGIN)));
        Arc::clone(origin)
    }
}

/// How host names become addresses, and which of those the broker may connect to.
#[derive(Clone, Copy)]
struct AddressRules {
    lookup: fn(String) -> BoxFuture<'static, std::io::Result<Vec<SocketAddr>>>,
    permits: fn(IpAddr) -> bool,
}

async fn look_up(host: String) -> std::io::Result<Vec<SocketAddr>> {
    Ok(tokio::net::lookup_host((host, 0)).await?.collect())
}

impl AddressRules {
    /// The addresses of `host`, if there are any and all of them are permitted. A mixed answer is
    /// rejected whole rather than reduced to its acceptable part.
    async fn resolve(self, host: &str) -> Result<Vec<SocketAddr>, Denied> {
        let addresses = match literal_address(host) {
            Some(address) => vec![SocketAddr::new(address, 0)],
            None => (self.lookup)(host.to_owned()).await.map_err(|_| Denied)?,
        };
        let permitted = |address: &SocketAddr| {
            let scoped = matches!(address, SocketAddr::V6(v6) if v6.scope_id() != 0);
            !scoped && (self.permits)(address.ip())
        };
        if addresses.is_empty() || !addresses.iter().all(permitted) {
            return Err(Denied);
        }
        Ok(addresses)
    }
}

/// The address `host` spells, in any of the ways URLs allow (`127.1`, `0x7f000001`).
fn literal_address(host: &str) -> Option<IpAddr> {
    match Host::parse(host) {
        Ok(Host::Ipv4(address)) => Some(address.into()),
        Ok(Host::Ipv6(address)) => Some(address.into()),
        _ => host.parse().ok(),
    }
}

type HttpClient = Decompression<Client<HttpsConnector<HttpConnector<Resolver>>, Empty<Bytes>>>;
type HttpResponse = Response<DecompressionBody<hyper::body::Incoming>>;

/// Resolves names by the rules, so the client connects to exactly the addresses that were checked.
#[derive(Clone)]
struct Resolver(AddressRules);

impl Service<Name> for Resolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = std::io::Error;
    type Future = BoxFuture<'static, std::io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let rules = self.0;
        Box::pin(async move {
            let addresses = rules.resolve(name.as_str()).await;
            addresses.map(Vec::into_iter).map_err(|Denied| {
                std::io::Error::other("The asset destination is not a permitted public address.")
            })
        })
    }
}

fn client(rules: AddressRules) -> Option<HttpClient> {
    /// Shared, because reading the system's root certificates for every conversion would cost more
    /// than the conversion. The first asset ever fetched creates it.
    static TLS: LazyLock<Option<ClientConfig>> = LazyLock::new(|| {
        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .ok()?
            .with_platform_verifier()
            .ok()?;
        Some(config.with_no_client_auth())
    });
    let mut tcp = HttpConnector::new_with_resolver(Resolver(rules));
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(TLS.clone()?)
        .https_or_http()
        .enable_http1()
        .wrap_connector(tcp);
    let client = Client::builder(TokioExecutor::new())
        .http1_max_buf_size(MAX_HEADER_BYTES)
        .build(connector);
    Some(Decompression::new(client))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::{network::policy::tests::options, tests::support::HttpServer};

    static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

    /// Sends every name to the loopback interface, where the test's server listens.
    const LOOPBACK: AddressRules = AddressRules {
        lookup: |_| Box::pin(async { Ok(vec![([127, 0, 0, 1], 0).into()]) }),
        permits: |_| true,
    };

    fn broker(server: &HttpServer, change: impl FnOnce(&mut NetworkOptions)) -> (AssetBroker, Url) {
        let origin = format!("http://assets.example.test:{}", server.port());
        let mut options = NetworkOptions {
            allowed_origins: vec![origin.clone()],
            ..options()
        };
        change(&mut options);
        let policy = Arc::new(AssetPolicy::new(&options));
        (
            AssetBroker::with_rules(options, policy, LOOPBACK),
            Url::parse(&origin).unwrap(),
        )
    }

    #[tokio::test]
    async fn an_allowed_asset_is_loaded_without_credentials() {
        let server = HttpServer::start().await;
        server.map("/style.css", "text/css", "body { color: green; }");
        let (broker, origin) = broker(&server, |_| {});

        let asset = broker
            .fetch(origin.join("/style.css").unwrap(), "GET")
            .await
            .ok()
            .unwrap();
        assert_eq!(asset.body, "body { color: green; }");
        assert_eq!(asset.content_type, "text/css");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        // Exactly what .NET sends: nothing names the browser, the document, or this server.
        let headers: Vec<_> = requests[0]
            .head
            .lines()
            .skip(1)
            .filter_map(|line| Some(line.split_once(':')?.0.to_lowercase()))
            .collect();
        assert_eq!(headers.len(), 2, "{headers:?}");
        assert!(headers.contains(&"host".to_owned()));
        assert!(headers.contains(&"accept-encoding".to_owned()));
    }

    #[tokio::test]
    async fn oversized_response_headers_are_denied() {
        for (size, allowed) in [(8 * 1024, true), (20 * 1024, false)] {
            let server = HttpServer::start().await;
            let content_type = format!("text/css\r\nX-Padding: {}", "x".repeat(size));
            server.map("/style.css", &content_type, "p {}");
            let (broker, origin) = broker(&server, |_| {});
            let asset = broker
                .fetch(origin.join("/style.css").unwrap(), "GET")
                .await;
            assert_eq!(asset.is_ok(), allowed, "{size}");
        }
    }

    #[tokio::test]
    async fn a_redirect_is_authorized_before_it_is_followed() {
        for destination in [
            "http://169.254.169.254/metadata",
            "https://elsewhere.example.test/image",
            "file:///etc/passwd",
        ] {
            let server = HttpServer::start().await;
            server.redirect("/image", destination);
            let (broker, origin) = broker(&server, |_| {});
            assert!(
                broker
                    .fetch(origin.join("/image").unwrap(), "GET")
                    .await
                    .is_err()
            );
            assert_eq!(server.requests().len(), 1, "{destination}");
        }

        let server = HttpServer::start().await;
        server.redirect("/image", "/moved");
        server.map("/moved", "image/png", "png");
        let (broker, origin) = broker(&server, |_| {});
        assert!(
            broker
                .fetch(origin.join("/image").unwrap(), "GET")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn requests_and_decoded_bytes_are_bounded() {
        let server = HttpServer::start().await;
        server.map("/image", "image/png", "1234");
        let (broker, origin) = broker(&server, |options| {
            options.max_requests = 2;
            options.max_response_bytes = 4;
            options.max_total_response_bytes = 5;
        });
        let url = origin.join("/image").unwrap();
        assert!(broker.fetch(url.clone(), "GET").await.is_ok());
        assert!(broker.fetch(url.clone(), "GET").await.is_err());
        assert!(broker.fetch(url, "GET").await.is_err());
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn oversized_responses_and_other_methods_are_denied() {
        let server = HttpServer::start().await;
        server.map("/image", "image/png", "1234");
        let (broker, origin) = broker(&server, |options| options.max_response_bytes = 3);
        let url = origin.join("/image").unwrap();
        assert!(!broker.may_fetch(&url, "POST"));
        assert!(broker.fetch(url.clone(), "POST").await.is_err());
        assert!(broker.fetch(url, "GET").await.is_err());
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn mixed_public_and_private_answers_are_rejected() {
        let rules = AddressRules {
            lookup: |_| {
                Box::pin(async { Ok(vec![([1, 1, 1, 1], 0).into(), ([127, 0, 0, 1], 0).into()]) })
            },
            permits: is_public_address,
        };
        assert!(rules.resolve("assets.example.test").await.is_err());
    }

    #[tokio::test]
    async fn spelled_out_loopback_addresses_need_no_lookup_to_be_denied() {
        let rules = AddressRules {
            lookup: |_| {
                LOOKUPS.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(vec![([1, 1, 1, 1], 0).into()]) })
            },
            permits: is_public_address,
        };
        for host in [
            "127.1",
            "2130706433",
            "0x7f000001",
            "::ffff:127.0.0.1",
            "[::1]",
        ] {
            assert!(rules.resolve(host).await.is_err(), "{host}");
        }
        assert_eq!(LOOKUPS.load(Ordering::Relaxed), 0);
        assert!(rules.resolve("assets.example.test").await.is_ok());
    }

    #[tokio::test]
    async fn the_real_rules_never_connect_to_an_allowlisted_private_address() {
        let server = HttpServer::start().await;
        let origin = server.base_url();
        let options = NetworkOptions {
            allowed_origins: vec![origin.clone()],
            ..options()
        };
        let policy = Arc::new(AssetPolicy::new(&options));
        let broker = AssetBroker::new(options, policy);
        assert!(
            broker
                .fetch(Url::parse(&origin).unwrap(), "GET")
                .await
                .is_err()
        );
        assert!(server.requests().is_empty());
    }
}
