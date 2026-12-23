//! The parts of `Atli.Reports.Hosting` and `Atli.Reports.Client` that gateway mode uses: tenant IDs
//! and prefixes, renderer records and where they are read from, the provisioning service's client,
//! and the `/convert` wire format.
//!
//! The gateway only reads records. Writing them, listing them, and generating renderer credentials
//! belong to the provisioner, which stays in .NET.

pub mod address;
mod azure;
mod file_store;
pub mod http_client;
mod key_vault;
pub mod provisioning;
mod record;
mod secret;
pub mod server_errors;
mod store;
pub mod tenant_id;
pub mod tenant_prefix;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod untrusted;
pub mod wire;

pub use file_store::FileRendererRecordStore;
pub use key_vault::KeyVaultRendererRecordStore;
pub use record::RendererRecord;
pub use secret::Secret;
pub use store::{
    RecordStoreKind, RecordStoreOptions, RendererRecordStore, StoreError, StoreOptionsError,
};
