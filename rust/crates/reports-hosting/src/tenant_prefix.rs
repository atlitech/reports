//! Tenant prefixes: a namespace of tenant IDs that one caller owns, such as `myapp-` for
//! `myapp-3f2504e0-4f89-11d3-9a0c-0305e82c3301`, so that an application can have a renderer per
//! workspace without configuring each one.

use crate::tenant_id;

/// The longest prefix: the 63 characters of a tenant ID less a 36-character GUID.
pub const MAX_LENGTH: usize = 27;

/// Whether `prefix` is 2 to 27 lowercase letters, digits, and hyphens, starting with a letter or
/// digit. It ends with a hyphen, so that `acme-` cannot own `acmecorp-1`.
pub fn is_valid(prefix: &str) -> bool {
    (2..=MAX_LENGTH).contains(&prefix.len()) && prefix.ends_with('-') && tenant_id::is_valid(prefix)
}

/// Whether `tenant_id` is a valid tenant ID that starts with `prefix` and continues past it.
pub fn owns(prefix: &str, tenant_id: &str) -> bool {
    tenant_id.len() > prefix.len()
        && tenant_id.starts_with(prefix)
        && tenant_id::is_valid(tenant_id)
}

/// Whether a tenant ID can fall under both prefixes, so that their owners would share tenants.
pub fn overlap(first: &str, second: &str) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_and_invalid_prefixes() {
        for prefix in [
            "a-",
            "myapp-",
            "my-app-",
            "0-",
            "abcdefghijklmnopqrstuvwxyz-",
        ] {
            assert!(is_valid(prefix), "{prefix}");
        }
        for prefix in [
            "",
            "-",
            "myapp",
            "-myapp-",
            "MyApp-",
            "my_app-",
            "myapp-\n",
            "abcdefghijklmnopqrstuvwxyz0-",
        ] {
            assert!(!is_valid(prefix), "{prefix:?}");
        }
    }

    #[test]
    fn the_longest_prefix_leaves_room_for_a_guid() {
        let prefix = format!("{}-", "a".repeat(MAX_LENGTH - 1));
        let tenant = format!("{prefix}3f2504e0-4f89-11d3-9a0c-0305e82c3301");
        assert!(is_valid(&prefix));
        assert_eq!(tenant.len(), 63);
        assert!(owns(&prefix, &tenant));
    }

    #[test]
    fn a_prefix_owns_valid_tenant_ids_that_continue_it() {
        for (tenant, owned) in [
            ("myapp-1", true),
            ("myapp-3f2504e0-4f89-11d3-9a0c-0305e82c3301", true),
            ("myapp-", false),
            ("myapp", false),
            ("myappx-1", false),
            ("other-1", false),
            ("myapp-UPPER", false),
            ("myapp-1\n", false),
        ] {
            assert_eq!(owns("myapp-", tenant), owned, "{tenant:?}");
        }
    }

    #[test]
    fn prefixes_overlap_when_one_starts_with_the_other() {
        for (first, second, overlaps) in [
            ("myapp-", "myapp-", true),
            ("myapp-", "myapp-eu-", true),
            ("myapp-eu-", "myapp-", true),
            ("myapp-", "myappx-", false),
            ("a-", "b-", false),
        ] {
            assert_eq!(overlap(first, second), overlaps, "{first} {second}");
        }
    }
}
