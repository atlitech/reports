use std::sync::Arc;

use reports_core::BoxFuture;

use crate::{
    FileRendererRecordStore, KeyVaultRendererRecordStore, RendererRecord, address, tenant_id,
};

/// Where renderer records live, one per tenant, as far as the gateway uses it: reading one.
pub trait RendererRecordStore: Send + Sync + 'static {
    /// The tenant's record, or `None` when it has none.
    fn get<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RendererRecord>, StoreError>>;
}

/// Why a record could not be read. No message quotes a record.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StoreError {
    #[error("{}", tenant_id::RULE)]
    InvalidTenantId,
    /// The store answered with something that is not the tenant's record.
    #[error("{0}")]
    InvalidData(String),
    /// Another user could have written the record.
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Io(String),
    /// The vault or the identity service refused or failed.
    #[error("{0}")]
    Azure(String),
    #[error("The record store did not answer in time.")]
    Timeout,
}

impl StoreError {
    /// The .NET exception type for the same failure, which logs and the health check name.
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::InvalidTenantId => "ArgumentException",
            Self::InvalidData(_) => "InvalidDataException",
            Self::Unauthorized(_) => "UnauthorizedAccessException",
            Self::Io(_) => "IOException",
            Self::Azure(_) => "RequestFailedException",
            Self::Timeout => "TaskCanceledException",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStoreKind {
    File,
    KeyVault,
}

/// Which store to use, and where it keeps records.
#[derive(Debug, Clone, Default)]
pub struct RecordStoreOptions {
    /// `File` (development and tests) or `KeyVault`, in any letter case.
    pub store: String,
    /// For `File`: the directory of record files.
    pub path: String,
    /// For `KeyVault`: the vault, such as `https://contoso.vault.azure.net/`.
    pub vault_uri: String,
    /// For `KeyVault`: a user-assigned managed identity's client ID; empty for the default identity.
    pub managed_identity_client_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct StoreOptionsError(pub String);

impl RecordStoreOptions {
    /// Checks the store and its address.
    pub fn validate(&self) -> Result<RecordStoreKind, StoreOptionsError> {
        let error = |message: &str| Err(StoreOptionsError(message.to_owned()));
        if self.store.eq_ignore_ascii_case("File") {
            if self.path.trim().is_empty() {
                return error(
                    "The File renderer record store needs Path, the directory of record files.",
                );
            }
            return Ok(RecordStoreKind::File);
        }
        if self.store.eq_ignore_ascii_case("KeyVault") {
            if address::parse_http(&self.vault_uri).is_none_or(|url| url.scheme() != "https") {
                return error(
                    "The KeyVault renderer record store needs VaultUri, an absolute HTTPS address such as https://contoso.vault.azure.net/.",
                );
            }
            return Ok(RecordStoreKind::KeyVault);
        }
        if self.store.trim().is_empty() {
            return error("No renderer record store is configured. Set Store to File or KeyVault.");
        }
        Err(StoreOptionsError(format!(
            "Unknown renderer record store '{}'. Use File or KeyVault.",
            self.store
        )))
    }

    /// Creates the store. Touches no network.
    pub fn create(&self) -> Result<Arc<dyn RendererRecordStore>, StoreOptionsError> {
        Ok(match self.validate()? {
            RecordStoreKind::File => Arc::new(FileRendererRecordStore::new(&self.path)),
            RecordStoreKind::KeyVault => Arc::new(
                KeyVaultRendererRecordStore::connect(
                    self.vault_uri.trim(),
                    &self.managed_identity_client_id,
                )
                .map_err(|error| StoreOptionsError(error.to_string()))?,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(store: &str, path: &str, vault: &str) -> RecordStoreOptions {
        RecordStoreOptions {
            store: store.into(),
            path: path.into(),
            vault_uri: vault.into(),
            managed_identity_client_id: String::new(),
        }
    }

    #[tokio::test]
    async fn store_names_are_case_insensitive() {
        for store in ["File", "file", "FILE"] {
            let options = options(store, "/tmp", "");
            assert_eq!(options.validate().unwrap(), RecordStoreKind::File);
            assert!(options.create().is_ok());
        }
        for store in ["KeyVault", "keyvault"] {
            let mut options = options(store, "", "https://contoso.vault.azure.net/");
            assert_eq!(options.validate().unwrap(), RecordStoreKind::KeyVault);
            assert!(options.create().is_ok());
            options.managed_identity_client_id = "00000000-0000-0000-0000-000000000001".into();
            assert!(options.create().is_ok());
        }
    }

    #[test]
    fn each_store_needs_its_address() {
        for path in ["", "  "] {
            let error = options("File", path, "").validate().unwrap_err();
            assert!(error.0.contains("Path"));
        }
        for vault in ["", "contoso", "http://contoso.vault.azure.net/"] {
            let error = options("KeyVault", "", vault).validate().unwrap_err();
            assert!(error.0.contains("VaultUri") && error.0.contains("HTTPS"));
        }
    }

    #[test]
    fn any_other_store_is_refused() {
        for (store, message) in [
            (
                "",
                "No renderer record store is configured. Set Store to File or KeyVault.",
            ),
            (
                "Redis",
                "Unknown renderer record store 'Redis'. Use File or KeyVault.",
            ),
        ] {
            assert_eq!(options(store, "", "").validate().unwrap_err().0, message);
        }
    }
}
