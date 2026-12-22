use std::fmt;

use serde_json::{Map, Value};
use url::Url;

use crate::{Secret, StoreError, address};

/// One customer's renderer, as the provisioner records it and the gateway routes to it.
#[derive(Clone, PartialEq, Eq)]
pub struct RendererRecord {
    /// The product tenant the renderer serves for its whole lifetime.
    pub tenant_id: String,
    /// The renderer's base address, which serves `POST /convert`.
    pub url: Url,
    /// The complete credential the gateway sends in `X-Reports-Api-Key`, unique to this renderer.
    pub api_key: Secret,
    pub sandbox_id: Option<String>,
    pub disk_image_id: Option<String>,
    /// When the provisioner created the renderer, as written.
    pub created_at: Option<String>,
    /// How many requests the renderer admits at once; `None` when unknown, as in records written
    /// before it was recorded.
    pub max_concurrent_requests: Option<i32>,
}

impl RendererRecord {
    /// Reads the record stored for `tenant_id` under `source` (a file or secret, for the message).
    ///
    /// Checked as strictly as on writing, so a record edited by hand cannot route a tenant to
    /// another tenant's renderer or present an empty credential.
    pub fn from_json(json: &[u8], tenant_id: &str, source: &str) -> Result<Self, StoreError> {
        // As a map first: the last of a repeated member counts, as in .NET.
        let record = serde_json::from_slice::<Map<String, Value>>(json)
            .ok()
            .and_then(|members| Self::from_members(&members))
            .ok_or_else(|| {
                StoreError::InvalidData(format!("{source} does not hold a renderer record."))
            })?;
        if record.tenant_id != tenant_id {
            return Err(StoreError::InvalidData(format!(
                "{source} holds the record of another tenant."
            )));
        }
        Ok(record)
    }

    fn from_members(members: &Map<String, Value>) -> Option<Self> {
        let required = |name: &str| members.get(name)?.as_str();
        // `None` for a member of the wrong type, `Some(None)` for a missing or null one.
        let optional = |name: &str| match members.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(value) => value.as_str().map(|text| Some(text.to_owned())),
        };
        let api_key = required("apiKey").filter(|key| !key.trim().is_empty())?;
        let created_at = match members.get("createdAt") {
            None => None,
            Some(value) => Some(value.as_str().filter(|text| is_timestamp(text))?.to_owned()),
        };
        let max_concurrent_requests = match members.get("maxConcurrentRequests") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let requests = i32::try_from(value.as_i64()?).ok()?;
                Some(requests).filter(|&requests| requests >= 1)?.into()
            }
        };
        Some(Self {
            tenant_id: required("tenantId")?.to_owned(),
            url: address::parse_http(required("url")?)?,
            api_key: Secret::new(api_key),
            sandbox_id: optional("sandboxId")?,
            disk_image_id: optional("diskImageId")?,
            created_at,
            max_concurrent_requests,
        })
    }
}

/// The record without its credential, so it can be logged.
impl fmt::Display for RendererRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        write!(
            f,
            "RendererRecord {{ TenantId = {}, Url = {}, SandboxId = {}, DiskImageId = {}, CreatedAt = {}, MaxConcurrentRequests = {} }}",
            self.tenant_id,
            self.url,
            text(&self.sandbox_id),
            text(&self.disk_image_id),
            text(&self.created_at),
            text(&self.max_concurrent_requests.map(|n| n.to_string())),
        )
    }
}

impl fmt::Debug for RendererRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Whether `text` is a date and time `System.Text.Json` reads:
/// `yyyy-MM-dd[Thh:mm[:ss[.f]][Z|+hh[:mm]]]`. Nothing here uses the time, but a record with a
/// damaged one is damaged.
fn is_timestamp(text: &str) -> bool {
    fn number(text: &str, digits: usize) -> Option<u32> {
        (text.len() == digits && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())?
    }
    fn date(text: &str) -> Option<bool> {
        let mut parts = text.splitn(3, '-');
        let year = number(parts.next()?, 4)?;
        let month = number(parts.next()?, 2)?;
        let day = number(parts.next()?, 2)?;
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 => 28 + u32::from(leap),
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        Some(year >= 1 && (1..=days).contains(&day))
    }
    fn time(text: &str) -> Option<bool> {
        let (clock, offset) = match text.find(['Z', '+', '-']) {
            Some(at) => text.split_at(at),
            None => (text, "Z"),
        };
        let offset_ok = offset == "Z" || {
            let (hours, minutes) = offset[1..].split_once(':').unwrap_or((&offset[1..], "00"));
            let (hours, minutes) = (number(hours, 2)?, number(minutes, 2)?);
            minutes <= 59 && hours * 60 + minutes <= 14 * 60
        };
        let mut parts = clock.splitn(3, ':');
        let hours = number(parts.next()?, 2)?;
        let minutes = number(parts.next()?, 2)?;
        let (seconds, fraction) = match parts.next() {
            None => ("00", None),
            Some(seconds) => match seconds.split_once('.') {
                None => (seconds, None),
                Some((seconds, fraction)) => (seconds, Some(fraction)),
            },
        };
        let seconds = number(seconds, 2)?;
        let fraction_ok = fraction.is_none_or(|digits| {
            (1..=16).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        });
        // ISO 8601 writes the end of a day as 24:00:00.
        let hours_ok = hours <= 23 || (hours == 24 && minutes == 0 && seconds == 0);
        Some(offset_ok && fraction_ok && hours_ok && minutes <= 59 && seconds <= 59)
    }
    match text.split_once('T') {
        None => date(text),
        Some((day, clock)) => date(day).zip(time(clock)).map(|(a, b)| a && b),
    }
    .unwrap_or(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const ACME: &str = r#"{"tenantId":"acme","url":"https://acme--8080.eastus2.adcproxy.io/","apiKey":"reports-0123456789ab.secret","sandboxId":"98c01b65","diskImageId":"c3d87d13","createdAt":"2026-10-04T01:50:55+00:00","maxConcurrentRequests":2}"#;

    fn read(json: &str) -> Result<RendererRecord, StoreError> {
        RendererRecord::from_json(json.as_bytes(), "acme", "The test")
    }

    #[test]
    fn a_records_text_leaves_its_api_key_out() {
        let record = read(ACME).unwrap();
        for text in [record.to_string(), format!("{record:?}")] {
            assert_eq!(
                text,
                "RendererRecord { TenantId = acme, Url = https://acme--8080.eastus2.adcproxy.io/, SandboxId = 98c01b65, DiskImageId = c3d87d13, CreatedAt = 2026-10-04T01:50:55+00:00, MaxConcurrentRequests = 2 }"
            );
        }
        assert_eq!(record.api_key.expose(), "reports-0123456789ab.secret");
    }

    #[test]
    fn optional_members_may_be_absent_or_null() {
        let record = read(
            r#"{"tenantId":"acme","url":"http://renderer.internal:8080","apiKey":"key","sandboxId":null,"maxConcurrentRequests":null,"later":[1]}"#,
        )
        .unwrap();
        assert_eq!(record.sandbox_id, None);
        assert_eq!(record.max_concurrent_requests, None);
        assert_eq!(record.created_at, None);
    }

    #[test]
    fn the_last_of_a_repeated_member_counts() {
        let record =
            read(r#"{"tenantId":"acme","url":"https://a/","apiKey":"k","url":"https://b/"}"#);
        assert_eq!(record.unwrap().url.as_str(), "https://b/");
    }

    #[test]
    fn anything_else_is_not_a_record() {
        for json in [
            "",
            "{",
            "null",
            "[]",
            "{}",
            "not json",
            r#"{"tenantId":"acme"}"#,
            r#"{"tenantId":"acme","url":"relative/path","apiKey":"k"}"#,
            r#"{"tenantId":"acme","url":"file:///etc/passwd","apiKey":"k"}"#,
            r#"{"tenantId":"acme","url":"https://renderer.example/","apiKey":""}"#,
            r#"{"tenantId":"acme","url":"https://renderer.example/","apiKey":" "}"#,
            r#"{"tenantId":"acme","url":"https://renderer.example/"}"#,
            r#"{"tenantId":"acme","Url":"https://renderer.example/","apiKey":"k"}"#,
            r#"{"tenantId":"acme","url":"https://r.example/","apiKey":"k","maxConcurrentRequests":0}"#,
            r#"{"tenantId":"acme","url":"https://r.example/","apiKey":"k","maxConcurrentRequests":2.0}"#,
            r#"{"tenantId":"acme","url":"https://r.example/","apiKey":"k","maxConcurrentRequests":"2"}"#,
            r#"{"tenantId":"acme","url":"https://r.example/","apiKey":"k","createdAt":null}"#,
            r#"{"tenantId":"acme","url":"https://r.example/","apiKey":"k","sandboxId":7}"#,
        ] {
            let error = read(json).unwrap_err();
            assert_eq!(
                error.to_string(),
                "The test does not hold a renderer record.",
                "{json}"
            );
        }
    }

    #[test]
    fn another_tenants_record_is_refused() {
        let error = RendererRecord::from_json(ACME.as_bytes(), "globex", "The test").unwrap_err();
        assert_eq!(
            error.to_string(),
            "The test holds the record of another tenant."
        );
    }

    #[test]
    fn timestamps_follow_system_text_json() {
        for text in [
            "2026-10-04",
            "2026-10-04T01:50:55",
            "2026-10-04T01:50Z",
            "2026-10-04T01:50:55+02",
            "2026-10-04T01:50:55.1234567890123456Z",
            "2026-10-04T24:00:00Z",
            "2024-02-29T00:00:00-08:00",
        ] {
            assert!(is_timestamp(text), "{text}");
        }
        for text in [
            "",
            "2026-10",
            "2026-02-30",
            "2026-10-04 01:50:55Z",
            "2026-10-04t01:50:55z",
            "2026-10-04T01:50:55.12345678901234567Z",
            "2026-10-04T01:50:55+15:00",
            "2026-10-04T24:00:01Z",
            "2026-10-04T01",
        ] {
            assert!(!is_timestamp(text), "{text}");
        }
    }
}
