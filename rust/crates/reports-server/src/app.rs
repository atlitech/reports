//! Puts the server together, starts it, and takes it down in order.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use reports_core::{Converter, HealthCheck, config::Config};
use reports_engine::{Engine, EngineOptions};
use reports_gateway::{Gateway, GatewayError, ServerMode};
use tokio::{net::TcpListener, time::Instant};

use crate::{
    connection::Connections,
    openapi::{self, OpenApi},
    security::{HttpsMetadata, MetadataSource, Security},
    settings::{self, AllowedHosts, Endpoint, HttpLimits, StartupError},
    telemetry::RequestTelemetry,
};

/// How long the browser may take to close when the shutdown timeout is used up. It must not outlive the
/// server.
pub(crate) const BROWSER_TIMEOUT: Duration = Duration::from_secs(5);

const LIFETIME: &str = "Microsoft.Hosting.Lifetime";

/// What every request needs.
pub(crate) struct App {
    pub(crate) security: Security,
    pub(crate) backend: Backend,
    pub(crate) health: Vec<Arc<dyn HealthCheck>>,
    pub(crate) limits: HttpLimits,
    pub(crate) allowed_hosts: Option<AllowedHosts>,
    pub(crate) openapi: OpenApi,
    pub(crate) telemetry: Option<Arc<RequestTelemetry>>,
    draining: AtomicBool,
}

impl App {
    /// Whether the server was told to stop.
    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }
}

/// Who converts. The gateway does so only for a tenant, which each request is admitted to first.
pub(crate) enum Backend {
    Engine(Arc<dyn Converter>),
    Gateway(Arc<Gateway>),
}

impl Backend {
    pub(crate) fn has_tenant_endpoints(&self) -> bool {
        matches!(self, Self::Gateway(gateway) if gateway.has_tenant_endpoints())
    }
}

/// What tests put in place of the real thing.
#[derive(Default)]
pub struct Overrides {
    /// Converts instead of the engine.
    pub converter: Option<Arc<dyn Converter>>,
    pub metadata: Option<Arc<dyn MetadataSource>>,
}

/// A configured server that has not started.
pub struct Server {
    pub(crate) app: Arc<App>,
    engine: Option<Arc<Engine>>,
    endpoints: Vec<Endpoint>,
    drain_delay: Duration,
    shutdown_timeout: Duration,
}

impl Server {
    /// Reads and validates the whole configuration. `exporting` turns request telemetry on.
    pub fn build(
        config: &Config,
        exporting: bool,
        overrides: Overrides,
    ) -> Result<Self, StartupError> {
        let mode = ServerMode::from_config(config)?;
        let drain_delay = settings::drain_delay(config)?;
        let shutdown_timeout = settings::shutdown_timeout(config)?;
        let endpoints = settings::endpoints(config)?;
        let limits = HttpLimits::from_config(config)?;

        let (backend, health, engine) = match mode {
            ServerMode::Integrated => {
                let engine = Engine::new(EngineOptions::from_config(config)?)?;
                let converter = overrides
                    .converter
                    .unwrap_or_else(|| Arc::clone(&engine) as _);
                let health = engine.health_checks();
                (Backend::Engine(converter), health, Some(engine))
            }
            ServerMode::Gateway => {
                let gateway = Gateway::from_config(config)?;
                let health = gateway.health_checks();
                (Backend::Gateway(gateway), health, None)
            }
        };
        let metadata = overrides
            .metadata
            .unwrap_or_else(|| Arc::new(HttpsMetadata::default()));
        let security = Security::from_config(config, metadata)?;
        let parts = openapi::Parts {
            gateway: matches!(backend, Backend::Gateway(_)),
            tenant_endpoints: backend.has_tenant_endpoints(),
        };
        Ok(Self {
            app: Arc::new(App {
                openapi: OpenApi::new(parts, security.openapi_scheme()),
                security,
                backend,
                health,
                limits,
                allowed_hosts: AllowedHosts::from_config(config),
                telemetry: exporting.then(|| Arc::new(RequestTelemetry::new())),
                draining: AtomicBool::new(false),
            }),
            engine,
            endpoints,
            drain_delay,
            shutdown_timeout,
        })
    }

    /// Warms the browser up, when configured, and only then listens: a server that answers is one
    /// that can convert, or knows why not.
    pub async fn start(self) -> Result<Running, StartupError> {
        if let Some(engine) = &self.engine {
            engine.start().await;
        }
        let mut running = Running {
            addresses: Vec::new(),
            connections: Connections::new(Arc::clone(&self.app)),
            app: self.app,
            engine: self.engine,
            drain_delay: self.drain_delay,
            shutdown_timeout: self.shutdown_timeout,
        };
        for endpoint in self.endpoints {
            let listeners = match bind(endpoint).await {
                Ok(listeners) => listeners,
                Err(error) => {
                    running.shutdown().await;
                    return Err(StartupError::Io(
                        format!("Failed to bind to address {endpoint}: {error}"),
                        error,
                    ));
                }
            };
            for listener in listeners {
                if let Ok(address) = listener.local_addr() {
                    running.addresses.push(address);
                    tracing::info!(
                        target: LIFETIME,
                        event_id = 14,
                        "Now listening on: http://{address}"
                    );
                }
                running.connections.listen(listener);
            }
        }
        Ok(running)
    }
}

impl From<GatewayError> for StartupError {
    fn from(error: GatewayError) -> Self {
        Self::Invalid(error.to_string())
    }
}

async fn bind(endpoint: Endpoint) -> std::io::Result<Vec<TcpListener>> {
    match endpoint {
        Endpoint::Address(address) => Ok(vec![TcpListener::bind(address).await?]),
        // Dual-stack, unless the system has no IPv6.
        Endpoint::Any(port) => match TcpListener::bind(("::", port)).await {
            Ok(listener) => Ok(vec![listener]),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Err(error),
            Err(_) => Ok(vec![TcpListener::bind(("0.0.0.0", port)).await?]),
        },
        Endpoint::Localhost(port) => {
            let first = TcpListener::bind(("127.0.0.1", port)).await?;
            let port = first.local_addr()?.port();
            // Likewise.
            let second = TcpListener::bind(("::1", port)).await.ok();
            Ok([Some(first), second].into_iter().flatten().collect())
        }
    }
}

/// A listening server.
pub struct Running {
    addresses: Vec<SocketAddr>,
    app: Arc<App>,
    connections: Arc<Connections>,
    engine: Option<Arc<Engine>>,
    drain_delay: Duration,
    shutdown_timeout: Duration,
}

impl Running {
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }

    /// Goes on accepting for the drain delay, or until `skip`, but closes each connection after its
    /// response and is no longer ready. Whoever balances the load needs that long to notice, and
    /// until then a server that stops listening loses the requests it is sent.
    pub async fn drain(&self, skip: impl Future<Output = ()>) {
        self.app.draining.store(true, Ordering::Relaxed);
        tokio::select! {
            () = tokio::time::sleep(self.drain_delay) => {}
            () = skip => {}
        }
    }

    /// Stops listening, and lets the requests in flight finish within the shutdown timeout. Requests left
    /// at its end are cut off. Then the browser closes, in what is left of that time, but it always gets
    /// [`BROWSER_TIMEOUT`].
    pub async fn shutdown(self) {
        let deadline = Instant::now() + self.shutdown_timeout;
        self.connections.close(deadline).await;
        if let Some(engine) = &self.engine {
            let least = Instant::now() + BROWSER_TIMEOUT;
            let _ = tokio::time::timeout_at(deadline.max(least), engine.shutdown()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn draining_lasts_as_long_as_configured_or_until_it_is_skipped() {
        let arguments = [
            "--urls=http://127.0.0.1:0",
            "--ReportsServer:Authentication:Mode=None",
            "--ReportsEngine:Browser:WarmUpOnStartup=false",
            "--HostOptions:DrainDelay=00:00:05",
        ];
        let config = crate::load([], arguments.map(str::to_owned).into()).unwrap();
        let server = Server::build(&config, false, Overrides::default()).unwrap();
        let running = server.start().await.unwrap();
        let started = Instant::now();
        running.drain(ready(())).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        running.drain(pending()).await;
        assert_eq!(started.elapsed().as_secs(), 5);
        running.shutdown().await;
    }
}
