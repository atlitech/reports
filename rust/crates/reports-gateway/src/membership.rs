use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use http::{HeaderMap, header::GetAll};
use reports_hosting::tenant_prefix;

use crate::{
    options::{CallerTenants, TENANT_HEADER},
    shared::{Clock, lock},
};

/// Resolves a conversion's product tenant from the authenticated caller's configured membership.
/// The tenant header is only a selector among the caller's own tenants; the body takes no part.
pub(crate) struct TenantMembership(HashMap<String, CallerTenants>);

/// A tenant the caller belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTenant {
    pub(crate) tenant_id: Arc<str>,
    /// Whether the tenant is the caller's through a prefix rather than listed: an
    /// application-managed tenant, whose renderer the provisioning service may create or delete.
    pub(crate) via_prefix: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantRejection {
    /// The caller belongs to no tenant: 403.
    NoTenants,
    /// The caller does not belong to the tenant it named: 403.
    NotMember,
    /// The caller named no tenant and does not have exactly one: 400.
    HeaderRequired,
    /// The header appears more than once, so which tenant is meant is ambiguous: 400.
    HeaderRepeated,
}

impl fmt::Display for TenantRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl TenantMembership {
    pub(crate) fn new(callers: &[CallerTenants]) -> Self {
        Self(
            callers
                .iter()
                .map(|caller| (caller.caller_id.clone(), caller.clone()))
                .collect(),
        )
    }

    /// The tenant of a conversion with these headers.
    pub(crate) fn resolve_headers(
        &self,
        caller_id: &str,
        headers: &HeaderMap,
    ) -> Result<ResolvedTenant, TenantRejection> {
        let values: GetAll<'_, _> = headers.get_all(TENANT_HEADER);
        let mut values = values.iter();
        let first = values.next();
        if self.0.contains_key(caller_id) && values.next().is_some() {
            return Err(TenantRejection::HeaderRepeated);
        }
        // Bytes that are not UTF-8 name no tenant, and are replaced with characters no ID has.
        let name = first.map(|value| String::from_utf8_lossy(value.as_bytes()));
        self.resolve(caller_id, name.as_deref())
    }

    /// The tenant the caller names. An empty name counts as none: a client that always sends the
    /// header gets the same answer as one that omits it.
    pub(crate) fn resolve(
        &self,
        caller_id: &str,
        name: Option<&str>,
    ) -> Result<ResolvedTenant, TenantRejection> {
        let caller = self.0.get(caller_id).ok_or(TenantRejection::NoTenants)?;
        let tenant = |id: &str, via_prefix| {
            Ok(ResolvedTenant {
                tenant_id: id.into(),
                via_prefix,
            })
        };
        let Some(name) = name.filter(|name| !name.is_empty()) else {
            return match (&caller.tenants[..], &caller.prefixes[..]) {
                ([only], []) => tenant(only, false),
                _ => Err(TenantRejection::HeaderRequired),
            };
        };
        // Validation keeps listed tenants out of every prefix, so no tenant is both.
        if caller.tenants.iter().any(|listed| listed == name) {
            return tenant(name, false);
        }
        if caller
            .prefixes
            .iter()
            .any(|prefix| tenant_prefix::owns(prefix, name))
        {
            return tenant(name, true);
        }
        Err(TenantRejection::NotMember)
    }
}

/// Requests in flight per key in this replica: conversions per tenant, and deletions per caller.
/// Full means `Busy`; nothing queues. A key has an entry only while it has a request in flight, so
/// the tenants callers make up under their prefixes leave nothing behind.
#[derive(Default)]
pub(crate) struct InFlightAdmission(Mutex<HashMap<Arc<str>, u32>>);

/// One request's slot, given back when dropped.
pub(crate) struct Lease {
    owner: Arc<InFlightAdmission>,
    key: Arc<str>,
}

impl InFlightAdmission {
    /// Takes one of the key's `limit` slots, or `None` when all are taken.
    pub(crate) fn try_acquire(self: &Arc<Self>, key: &Arc<str>, limit: u32) -> Option<Lease> {
        let mut active = lock(&self.0);
        let count = active.get(key).copied().unwrap_or(0);
        if count >= limit {
            return None;
        }
        active.insert(key.clone(), count + 1);
        Some(Lease {
            owner: self.clone(),
            key: key.clone(),
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = lock(&self.owner.0);
        if let Some(count) = active.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.key);
            }
        }
    }
}

/// Each caller's budget, in this replica, of record lookups for tenants under its prefixes that the
/// gateway has no answer for. A caller can name a new tenant on every request, and each costs a read
/// of a remote vault whose throttling would fail every tenant's reads.
///
/// A bucket of a second's worth of lookups, refilled continuously. Only configured callers with a
/// prefix get one.
pub(crate) struct NewTenantLookups {
    per_second: u32,
    clock: Arc<dyn Clock>,
    /// The lookups each caller has left, and when that was last brought up to date.
    buckets: Mutex<HashMap<String, (f64, Duration)>>,
}

impl NewTenantLookups {
    pub(crate) fn new(per_second: u32, clock: Arc<dyn Clock>) -> Self {
        Self {
            per_second,
            clock,
            buckets: Mutex::default(),
        }
    }

    pub(crate) const fn per_second(&self) -> u32 {
        self.per_second
    }

    /// Takes one lookup from the caller's budget; `false` when it is spent.
    pub(crate) fn try_take(&self, caller_id: &str) -> bool {
        let full = f64::from(self.per_second);
        let now = self.clock.now();
        let mut buckets = lock(&self.buckets);
        let (tokens, updated) = buckets.entry(caller_id.to_owned()).or_insert((full, now));
        let elapsed = now.saturating_sub(*updated).as_secs_f64();
        *tokens = full.min(elapsed.mul_add(full, *tokens));
        *updated = now;
        if *tokens < 1.0 {
            return false;
        }
        *tokens -= 1.0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_free_again_once_its_lease_drops() {
        let admission = Arc::new(InFlightAdmission::default());
        let (acme, globex) = ("acme".into(), "globex".into());
        let first = admission.try_acquire(&acme, 2);
        let second = admission.try_acquire(&acme, 2);
        assert!(first.is_some() && second.is_some());
        assert!(admission.try_acquire(&acme, 2).is_none());
        assert!(admission.try_acquire(&globex, 1).is_some());
        drop(first);
        assert!(admission.try_acquire(&acme, 2).is_some());
        drop(second);
        assert!(lock(&admission.0).is_empty());
    }
}
