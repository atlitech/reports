use std::sync::Arc;

/// The authenticated caller. The server's authentication puts it in the request's extensions
/// before admission and the gateway run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The configured caller ID; `anonymous` only when authentication is explicitly `None`.
    pub id: Arc<str>,
    /// The admission partition (the .NET `PartitionClaim`).
    pub partition: Arc<str>,
    pub permissions: Arc<[String]>,
}

impl Caller {
    pub fn anonymous() -> Self {
        Self {
            id: Arc::from("anonymous"),
            partition: Arc::from("anonymous"),
            permissions: Arc::from([]),
        }
    }

    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }
}
