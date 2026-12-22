//! Puts the server together, starts it, and takes it down in order.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use reports_core::{Converter, HealthCheck, config::Config};
use reports_engine::{Engine, EngineOptions};
use reports_gateway::{Gateway, GatewayError, ServerMode};
use tokio::{net::TcpListener, time::Instant};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    connection,
    http_service::HttpService,
    openapi::{self, OpenApi},
    security::{HttpsMetadata, MetadataSource, Security},
    settings::{self, AllowedHosts, Endpoint, HttpLimits, StartupError},
    telemetry::RequestTelemetry,
};

const LIFETIME: &str = "Microsoft.Hosting.Lifetime";

/// What every request needs.
pub(crate) struct App {
    pub(crate) security: Security,
    pub(crate) converter: Arc<dyn Converter>,
    pub(crate) health: Vec<Arc<dyn HealthCheck>>,
    pub(crate) gateway: Option<Arc<Gateway>>,
    pub(crate) limits: HttpLimits,
    pub(crate) allowed_hosts: Option<AllowedHosts>,
    pub(crate) openapi: OpenApi,
    pub(crate) telemetry: Option<Arc<RequestTelemetry>>,
}

/// What tests put in place of the real thing.
#[derive(Default)]
pub struct Overrides {
    /// Converts instead of the engine or the gateway.
    pub converter: Option<Arc<dyn Converter>>,
    pub metadata: Option<Arc<dyn MetadataSource>>,
}

/// A configured server that has not started.
pub struct Server {
    app: Arc<App>,
    engine: Option<Arc<Engine>>,
    endpoints: Vec<Endpoint>,
    shutdown_timeout: Duration,
}

impl Server {
    /// Reads and validates the whole configuration. `exporting` turns request telemetry on.
    pub async fn build(
        config: &Config,
        exporting: bool,
        overrides: Overrides,
    ) -> Result<Self, StartupError> {
        let mode = ServerMode::from_config(config)?;
        let shutdown_timeout = settings::shutdown_timeout(config)?;
        let endpoints = settings::endpoints(config)?;
        let limits = HttpLimits::from_config(config)?;

        let gateway = match mode {
            ServerMode::Integrated => None,
            ServerMode::Gateway => Some(Gateway::from_config(config).await?),
        };
        let metadata = overrides
            .metadata
            .unwrap_or_else(|| Arc::new(HttpsMetadata::default()));
        let security = Security::from_config(config, metadata)?;
        let engine = match mode {
            ServerMode::Integrated => Some(Engine::new(EngineOptions::from_config(config)?)?),
            ServerMode::Gateway => None,
        };

        let (converter, health): (Arc<dyn Converter>, _) = match (&gateway, &engine) {
            (Some(gateway), _) => (Arc::clone(gateway) as _, gateway.health_checks()),
            (None, Some(engine)) => (Arc::clone(engine) as _, engine.health_checks()),
            (None, None) => unreachable!("one of the two modes is on"),
        };
        let parts = openapi::Parts {
            gateway: gateway.is_some(),
            tenant_endpoints: gateway
                .as_ref()
                .is_some_and(|gateway| gateway.has_tenant_endpoints()),
        };
        Ok(Self {
            app: Arc::new(App {
                openapi: OpenApi::new(parts, security.openapi_scheme()),
                security,
                converter: overrides.converter.unwrap_or(converter),
                health,
                gateway,
                limits,
                allowed_hosts: AllowedHosts::from_config(config),
                telemetry: exporting.then(|| Arc::new(RequestTelemetry::new())),
            }),
            engine,
            endpoints,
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
            connections: TaskTracker::new(),
            listeners: TaskTracker::new(),
            stopping: CancellationToken::new(),
            aborting: CancellationToken::new(),
            engine: self.engine,
            shutdown_timeout: self.shutdown_timeout,
        };
        let service = HttpService::new(Arc::clone(&self.app));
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
                running.listeners.spawn(connection::serve(
                    listener,
                    service.clone(),
                    self.app.limits.clone(),
                    running.connections.clone(),
                    running.stopping.clone(),
                    running.aborting.clone(),
                ));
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
    connections: TaskTracker,
    listeners: TaskTracker,
    stopping: CancellationToken,
    aborting: CancellationToken,
    engine: Option<Arc<Engine>>,
    shutdown_timeout: Duration,
}

impl Running {
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }

    /// Stops listening, lets the requests in flight finish, and closes the browser, all within the
    /// shutdown timeout. Requests left at its end are cut off.
    pub async fn shutdown(self) {
        let deadline = Instant::now() + self.shutdown_timeout;
        self.stopping.cancel();
        self.listeners.close();
        self.listeners.wait().await;
        self.connections.close();
        if tokio::time::timeout_at(deadline, self.connections.wait())
            .await
            .is_err()
        {
            self.aborting.cancel();
            self.connections.wait().await;
        }
        if let Some(engine) = &self.engine {
            // The browser closes even when draining used the budget up: it must not outlive the
            // server. The engine bounds this itself.
            let least = Instant::now() + Duration::from_secs(5);
            let _ = tokio::time::timeout_at(deadline.max(least), engine.shutdown()).await;
        }
    }
}
