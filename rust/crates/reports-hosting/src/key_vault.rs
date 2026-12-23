use std::sync::Arc;

use azure_core::{
    credentials::TokenCredential,
    error::ErrorKind,
    http::{ClientOptions, StatusCode},
};
use azure_security_keyvault_secrets::{SecretClient, SecretClientOptions};
use reports_core::BoxFuture;
use serde_json::Value;

use crate::{RendererRecord, RendererRecordStore, StoreError, azure, tenant_id};

/// The prefix of every record's secret name.
const SECRET_PREFIX: &str = "renderer-";

/// Records as Key Vault secrets named `renderer-<tenant>`, each holding the record as JSON. The
/// provisioner replaces a record with a new secret version, in one step.
pub struct KeyVaultRendererRecordStore {
    client: SecretClient,
}

impl KeyVaultRendererRecordStore {
    /// A store over the vault at `vault_uri`, read with the managed identity `client_id` or, when
    /// that is blank, the environment's own identity. Sends nothing yet.
    pub(crate) fn connect(vault_uri: &str, client_id: &str) -> Result<Self, StoreError> {
        let transport =
            azure::transport(true).map_err(|error| StoreError::Azure(error.to_string()))?;
        Self::new(
            vault_uri,
            azure::credential(client_id).map_err(StoreError::Azure)?,
            azure::client_options(transport),
        )
    }

    fn new(
        vault_uri: &str,
        credential: Arc<dyn TokenCredential>,
        client_options: ClientOptions,
    ) -> Result<Self, StoreError> {
        let options = SecretClientOptions {
            client_options,
            ..SecretClientOptions::default()
        };
        let client =
            SecretClient::new(vault_uri, credential, Some(options)).map_err(|e| failed(&e))?;
        Ok(Self { client })
    }

    async fn read(&self, tenant_id: &str) -> Result<Option<RendererRecord>, StoreError> {
        if !tenant_id::is_valid(tenant_id) {
            return Err(StoreError::InvalidTenantId);
        }
        let name = format!("{SECRET_PREFIX}{tenant_id}");
        let secret = match self.client.get_secret(&name, None).await {
            Ok(response) => response.into_model().map_err(|error| failed(&error))?,
            Err(error) if is_missing(&error) => return Ok(None),
            Err(error) => return Err(failed(&error)),
        };
        let json = secret.value.unwrap_or_default();
        let source = format!("The Key Vault secret {name}");
        RendererRecord::from_json(json.as_bytes(), tenant_id, &source).map(Some)
    }
}

impl RendererRecordStore for KeyVaultRendererRecordStore {
    fn get<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RendererRecord>, StoreError>> {
        Box::pin(self.read(tenant_id))
    }
}

fn failed(error: &azure_core::Error) -> StoreError {
    StoreError::Azure(error.to_string())
}

/// Whether the vault has no such secret, or a disabled one, which is no record: the provisioner
/// disables a secret before it deletes it. The vault refuses to read a disabled secret with `403`
/// and the inner error code `SecretDisabled`; other `403`s, such as a missing role, are real
/// failures.
fn is_missing(error: &azure_core::Error) -> bool {
    let ErrorKind::HttpResponse {
        status,
        raw_response,
        ..
    } = error.kind()
    else {
        return false;
    };
    match status {
        StatusCode::NotFound => true,
        StatusCode::Forbidden => raw_response
            .as_ref()
            .and_then(|response| serde_json::from_slice::<Value>(response.body()).ok())
            .is_some_and(|body| {
                let mut error = body.get("error");
                while let Some(level) = error {
                    if level.get("code").and_then(Value::as_str) == Some("SecretDisabled") {
                        return true;
                    }
                    error = level.get("innererror");
                }
                false
            }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use azure_core::{
        credentials::{AccessToken, TokenRequestOptions},
        http::Transport,
        time::OffsetDateTime,
    };
    use serde_json::json;

    use super::*;
    use crate::{
        azure::tests::{FakeAzure, Seen},
        record::tests::ACME,
    };

    const CHALLENGE: &str = r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://vault.azure.net""#;

    #[derive(Debug)]
    struct FakeCredential;

    #[async_trait::async_trait]
    impl TokenCredential for FakeCredential {
        async fn get_token(
            &self,
            scopes: &[&str],
            _: Option<TokenRequestOptions<'_>>,
        ) -> azure_core::Result<AccessToken> {
            assert_eq!(scopes, ["https://vault.azure.net/.default"]);
            let expires = OffsetDateTime::now_utc() + azure_core::time::Duration::hours(1);
            Ok(AccessToken::new("entra-token", expires))
        }
    }

    /// A vault that challenges a request without a token and gives others `answer`.
    fn vault(
        challenge: &'static str,
        answer: impl Fn(&Seen) -> (u16, String) + Send + Sync + 'static,
    ) -> (KeyVaultRendererRecordStore, Arc<FakeAzure>) {
        let azure = FakeAzure::new(move |request| {
            if request.header("authorization").is_none() {
                let headers = vec![("www-authenticate", challenge.to_owned())];
                return (401, headers, "{}".into());
            }
            assert_eq!(request.header("authorization"), Some("Bearer entra-token"));
            let (status, body) = answer(request);
            (status, vec![], body)
        });
        let store = KeyVaultRendererRecordStore::new(
            "https://contoso.vault.azure.net/",
            Arc::new(FakeCredential),
            azure::client_options(Transport::new(azure.clone())),
        );
        (store.unwrap(), azure)
    }

    fn secret(value: &str) -> (u16, String) {
        let id = "https://contoso.vault.azure.net/secrets/renderer-acme/1";
        (
            200,
            json!({"value": value, "id": id, "attributes": {"enabled": true}}).to_string(),
        )
    }

    #[tokio::test]
    async fn a_record_is_the_value_of_the_secret_named_for_its_tenant() {
        let (store, azure) = vault(CHALLENGE, |_| secret(ACME));
        let record = store.get("acme").await.unwrap().unwrap();
        assert_eq!(record.tenant_id, "acme");
        store.get("acme").await.unwrap();

        let seen = azure.seen();
        // The first request discovers the vault's audience; later ones carry the token at once.
        assert_eq!(seen.len(), 3);
        for request in &seen {
            assert!(
                request
                    .url
                    .starts_with("https://contoso.vault.azure.net/secrets/renderer-acme")
            );
            assert!(request.url.ends_with("api-version=2025-07-01"));
            assert!(request.header("traceparent").is_none());
        }
    }

    #[tokio::test]
    async fn a_missing_or_disabled_secret_is_no_record() {
        for (status, body) in [
            (
                404,
                json!({"error": {"code": "SecretNotFound", "message": "gone"}}),
            ),
            (
                403,
                json!({"error": {"code": "Forbidden", "message": "Operation get is not allowed on a disabled secret.", "innererror": {"code": "SecretDisabled"}}}),
            ),
        ] {
            let (store, _) = vault(CHALLENGE, move |_| (status, body.to_string()));
            assert!(store.get("acme").await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn a_refused_read_is_not_taken_for_a_missing_record() {
        let (store, _) = vault(CHALLENGE, |_| {
            (403, json!({"error": {"code": "Forbidden", "message": "Caller is not authorized to perform action on resource.", "innererror": {"code": "ForbiddenByRbac"}}}).to_string())
        });
        let error = store.get("acme").await.unwrap_err();
        assert!(matches!(error, StoreError::Azure(_)));
        assert!(!error.to_string().contains("entra-token"));
    }

    #[tokio::test]
    async fn a_secret_that_is_not_the_tenants_record_is_refused() {
        for (value, end) in [
            (
                "not json",
                "renderer-globex does not hold a renderer record.",
            ),
            (ACME, "renderer-globex holds the record of another tenant."),
        ] {
            let (store, _) = vault(CHALLENGE, move |_| secret(value));
            let error = store.get("globex").await.unwrap_err();
            assert!(matches!(error, StoreError::InvalidData(_)));
            assert!(error.to_string().ends_with(end), "{error}");
        }
    }

    #[tokio::test]
    async fn no_token_goes_to_a_vault_that_names_another_audience() {
        let (store, azure) = vault(
            r#"Bearer authorization="https://login.microsoftonline.com/t", resource="https://management.azure.com""#,
            |_| secret(ACME),
        );
        assert!(store.get("acme").await.is_err());
        assert!(
            azure
                .seen()
                .iter()
                .all(|request| request.header("authorization").is_none())
        );
    }

    #[tokio::test]
    async fn a_throttled_read_is_tried_again() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (store, _) = vault(CHALLENGE, move |_| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                (429, "{}".into())
            } else {
                secret(ACME)
            }
        });
        assert!(store.get("acme").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_invalid_tenant_id_reads_nothing() {
        let (store, azure) = vault(CHALLENGE, |_| secret(ACME));
        for tenant in ["", "Acme", "../acme", "a/b"] {
            let error = store.get(tenant).await.unwrap_err();
            assert!(matches!(error, StoreError::InvalidTenantId));
        }
        assert!(azure.seen().is_empty());
    }
}
