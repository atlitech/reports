//! Microsoft Entra identities for the Key Vault store.

use std::{env, fmt, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use azure_core::{
    credentials::TokenCredential,
    http::{
        AsyncRawResponse, ClientOptions, ExponentialRetryOptions, HttpClient, Request,
        RetryOptions, Transport,
    },
    time::Duration,
};
use azure_identity::{
    ClientAssertionCredentialOptions, ManagedIdentityCredential, ManagedIdentityCredentialOptions,
    UserAssignedId, WorkloadIdentityCredential, WorkloadIdentityCredentialOptions,
};

use crate::http_client::{CLIENT_LIFETIME, CONNECT_TIMEOUT, IDLE_TIMEOUT, Renewed};

/// The SDK's transport over the gateway's own client: no redirects, a 10 second connect timeout,
/// and connections that are replaced regularly.
struct GatewayTransport(Renewed<reqwest::Client, reqwest::Error>);

impl fmt::Debug for GatewayTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GatewayTransport")
    }
}

#[async_trait]
impl HttpClient for GatewayTransport {
    async fn execute_request(&self, request: &Request) -> azure_core::Result<AsyncRawResponse> {
        self.0.get().execute_request(request).await
    }
}

pub(crate) fn transport(proxy: bool) -> Result<Transport, reqwest::Error> {
    let clients = Renewed::new(CLIENT_LIFETIME, move || {
        // Decompression and HTTP/2 are not compiled in here, but another crate in the build could
        // switch them on for all. The SDK retries.
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            .http1_only()
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(IDLE_TIMEOUT);
        if proxy { builder } else { builder.no_proxy() }.build()
    })?;
    Ok(Transport::new(Arc::new(GatewayTransport(clients))))
}

/// Client options with the retries .NET's Azure clients make: three, after about 0.8, 1.6, and 3.2
/// seconds or the service's longer `Retry-After`. The SDK doubles the initial delay before its first
/// retry.
pub(crate) fn client_options(transport: Transport) -> ClientOptions {
    ClientOptions {
        transport: Some(transport),
        retry: RetryOptions::exponential(ExponentialRetryOptions {
            initial_delay: Duration::milliseconds(400),
            max_retries: 3,
            ..ExponentialRetryOptions::default()
        }),
        ..ClientOptions::default()
    }
}

/// Which identity to use.
#[derive(Debug, PartialEq, Eq)]
enum Identity {
    /// Kubernetes workload identity: a projected service account token exchanged for an Entra token.
    Workload {
        client_id: String,
        tenant_id: String,
        token_file: PathBuf,
    },
    /// The platform's managed identity (Container Apps, App Service, or a virtual machine), user
    /// assigned when it has a client ID.
    Managed { client_id: Option<String> },
}

impl Identity {
    /// The managed identity named `client_id`, or the environment's own: the workload identity when
    /// the pod has one, else the managed identity `AZURE_CLIENT_ID` names, else the system-assigned
    /// one.
    fn choose(client_id: &str, variable: impl Fn(&str) -> Option<String>) -> Self {
        let variable = |name| variable(name).filter(|value| !value.is_empty());
        let named = Some(client_id.trim().to_owned()).filter(|id| !id.is_empty());
        // A platform endpoint serves the identity a setting names; the token exchange stands in for
        // it only on Kubernetes, where there is no such endpoint.
        let has_endpoint = variable("IDENTITY_ENDPOINT").is_some();
        let exchange = variable("AZURE_TENANT_ID").zip(variable("AZURE_FEDERATED_TOKEN_FILE"));
        let client_id = named.clone().or_else(|| variable("AZURE_CLIENT_ID"));
        match (client_id, exchange) {
            (Some(client_id), Some((tenant_id, token_file)))
                if named.is_none() || !has_endpoint =>
            {
                Self::Workload {
                    client_id,
                    tenant_id,
                    token_file: token_file.into(),
                }
            }
            (client_id, _) => Self::Managed { client_id },
        }
    }

    fn credential(self) -> Result<Arc<dyn TokenCredential>, String> {
        let transport = |proxy| {
            transport(proxy)
                .map_err(|error| format!("The HTTP client could not be created: {error}"))
        };
        match self {
            // The metadata service is link-local, so never behind a proxy.
            Self::Managed { .. } => self.credential_over(transport(false)?),
            Self::Workload { .. } => self.credential_over(transport(true)?),
        }
        .map_err(|error| error.to_string())
    }

    fn credential_over(self, transport: Transport) -> azure_core::Result<Arc<dyn TokenCredential>> {
        let client_options = ClientOptions {
            transport: Some(transport),
            ..ClientOptions::default()
        };
        Ok(match self {
            Self::Workload {
                client_id,
                tenant_id,
                token_file,
            } => WorkloadIdentityCredential::new(Some(WorkloadIdentityCredentialOptions {
                credential_options: ClientAssertionCredentialOptions { client_options },
                client_id: Some(client_id),
                tenant_id: Some(tenant_id),
                token_file_path: Some(token_file),
            }))?,
            Self::Managed { client_id } => {
                ManagedIdentityCredential::new(Some(ManagedIdentityCredentialOptions {
                    user_assigned_id: client_id.map(UserAssignedId::ClientId),
                    client_options,
                }))?
            }
        })
    }
}

/// The credential the gateway reads the vault with. It never prompts and never uses a developer's
/// own sign-in.
pub(crate) fn credential(client_id: &str) -> Result<Arc<dyn TokenCredential>, String> {
    Identity::choose(client_id, |name| env::var(name).ok()).credential()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use azure_core::http::{Body, StatusCode, headers::Headers};

    use super::*;

    type Answer = dyn Fn(&Seen) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync;

    /// A request as the SDK hands it to its transport.
    #[derive(Debug, Clone)]
    pub(crate) struct Seen {
        pub(crate) url: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: String,
    }

    impl Seen {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.as_str())
        }
    }

    /// Answers in place of Azure, so no test reaches it.
    pub(crate) struct FakeAzure {
        answer: Box<Answer>,
        seen: Mutex<Vec<Seen>>,
    }

    impl std::fmt::Debug for FakeAzure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("FakeAzure")
        }
    }

    impl FakeAzure {
        pub(crate) fn new(
            answer: impl Fn(&Seen) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                answer: Box::new(answer),
                seen: Mutex::default(),
            })
        }

        pub(crate) fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl HttpClient for FakeAzure {
        async fn execute_request(&self, request: &Request) -> azure_core::Result<AsyncRawResponse> {
            let body = match request.body() {
                Body::Bytes(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                Body::SeekableStream(_) => panic!("a stream"),
            };
            let seen = Seen {
                url: request.url().to_string(),
                headers: request
                    .headers()
                    .iter()
                    .map(|(name, value)| (name.as_str().into(), value.as_str().into()))
                    .collect(),
                body,
            };
            self.seen.lock().unwrap().push(seen.clone());
            let (status, headers, body) = (self.answer)(&seen);
            let mut answer = Headers::new();
            for (name, value) in headers {
                answer.insert(name, value);
            }
            Ok(AsyncRawResponse::from_bytes(
                StatusCode::from(status),
                answer,
                body,
            ))
        }
    }

    fn choose(client_id: &str, variables: &[(&str, &str)]) -> Identity {
        Identity::choose(client_id, |name| {
            variables
                .iter()
                .find(|(found, _)| *found == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    const POD: [(&str, &str); 3] = [
        ("AZURE_CLIENT_ID", "pod-client"),
        ("AZURE_TENANT_ID", "tenant"),
        ("AZURE_FEDERATED_TOKEN_FILE", "/token"),
    ];

    fn workload(client_id: &str) -> Identity {
        Identity::Workload {
            client_id: client_id.into(),
            tenant_id: "tenant".into(),
            token_file: "/token".into(),
        }
    }

    fn managed(client_id: Option<&str>) -> Identity {
        Identity::Managed {
            client_id: client_id.map(str::to_owned),
        }
    }

    #[test]
    fn the_identity_follows_the_setting_then_the_environment() {
        assert_eq!(choose("", &[]), managed(None));
        assert_eq!(choose("  ", &[("AZURE_CLIENT_ID", "")]), managed(None));
        assert_eq!(choose(" mine ", &[]), managed(Some("mine")));
        assert_eq!(
            choose("", &[("AZURE_CLIENT_ID", "env")]),
            managed(Some("env"))
        );
        assert_eq!(choose("", &POD), workload("pod-client"));
        assert_eq!(choose("mine", &POD), workload("mine"));
        let mut both = POD.to_vec();
        both.push(("IDENTITY_ENDPOINT", "http://localhost/token"));
        assert_eq!(choose("mine", &both), managed(Some("mine")));
        assert_eq!(choose("", &both), workload("pod-client"));
    }

    #[tokio::test]
    async fn a_workload_identity_exchanges_its_service_account_token() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "projected-token").unwrap();
        let azure = FakeAzure::new(|_| {
            let body = r#"{"token_type":"Bearer","expires_in":3599,"access_token":"entra-token"}"#;
            (200, vec![], body.into())
        });
        let identity = Identity::Workload {
            client_id: "client".into(),
            tenant_id: "tenant".into(),
            token_file: file.path().into(),
        };
        let credential = identity
            .credential_over(Transport::new(azure.clone()))
            .unwrap();
        for _ in 0..2 {
            let token = credential
                .get_token(&["https://vault.azure.net/.default"], None)
                .await
                .unwrap();
            assert_eq!(token.token.secret(), "entra-token");
        }
        // The second token came from the cache.
        let seen = azure.seen();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].url.ends_with("/tenant/oauth2/v2.0/token"));
        assert!(seen[0].url.starts_with("https://"));
        for part in [
            "client_id=client",
            "scope=https%3A%2F%2Fvault.azure.net%2F.default",
            "client_assertion=projected-token",
            "grant_type=client_credentials",
        ] {
            assert!(seen[0].body.contains(part), "{part}");
        }
        assert!(!format!("{credential:?}").contains("token\""));
    }

    #[tokio::test]
    async fn a_managed_identity_asks_the_metadata_service() {
        if env::var_os("IDENTITY_ENDPOINT").is_some() || env::var_os("MSI_ENDPOINT").is_some() {
            return;
        }
        let azure = FakeAzure::new(|_| {
            let body = r#"{"access_token":"entra-token","expires_on":"4102444800","resource":"https://vault.azure.net","token_type":"Bearer"}"#;
            (200, vec![], body.into())
        });
        let credential = managed(Some("client"))
            .credential_over(Transport::new(azure.clone()))
            .unwrap();
        let token = credential
            .get_token(&["https://vault.azure.net/.default"], None)
            .await
            .unwrap();
        assert_eq!(token.token.secret(), "entra-token");
        let seen = azure.seen();
        assert!(
            seen[0]
                .url
                .starts_with("http://169.254.169.254/metadata/identity/oauth2/token?")
        );
        assert!(seen[0].url.contains("client_id=client"));
        assert!(
            seen[0]
                .url
                .contains("resource=https%3A%2F%2Fvault.azure.net")
        );
        assert_eq!(seen[0].header("metadata"), Some("true"));
    }
}
