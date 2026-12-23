//! The server's `OpenAPI` document, its public contract.
//!
//! The text is the .NET server's own output in gateway mode with on-demand renderers, which has
//! everything; the other modes leave parts out. The tests tie it to the reader's properties.

use bytes::Bytes;
use serde_json::{Value, json};

const DOCUMENT: &str = include_str!("openapi.json");
/// Where the document names the server's own address, which depends on the request.
const SERVER: &str = "{server}";

/// The document, split at the server's address.
pub(crate) struct OpenApi {
    before: String,
    after: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Parts {
    pub(crate) gateway: bool,
    pub(crate) tenant_endpoints: bool,
}

impl OpenApi {
    /// `security` describes the credential callers need, if any.
    pub(crate) fn new(parts: Parts, security: Option<Value>) -> Self {
        const SCHEME: &str = "ReportsAuthentication";
        let mut document: Value =
            serde_json::from_str(DOCUMENT).expect("the embedded document is valid JSON");
        document["info"]["version"] = env!("CARGO_PKG_VERSION").into();
        if !parts.tenant_endpoints {
            remove(&mut document["paths"], "/tenants/{tenantId}");
            if let Some(tags) = document["tags"].as_array_mut() {
                tags.retain(|tag| tag["name"] != "Tenants");
            }
        }
        if !parts.gateway {
            remove(&mut document["paths"]["/convert"]["post"], "parameters");
        }
        if let Some(scheme) = security {
            document["components"]["securitySchemes"] = json!({ SCHEME: scheme });
            document["security"] = json!([{ SCHEME: [] }]);
        }
        let text = document.to_string();
        let (before, after) = text
            .split_once(SERVER)
            .expect("the embedded document names the server");
        Self {
            before: before.to_owned(),
            after: after.to_owned(),
        }
    }

    pub(crate) fn render(&self, host: &str) -> Bytes {
        let url = Value::from(format!("http://{host}")).to_string();
        // The quotes are part of the document.
        let url = &url[1..url.len() - 1];
        [&self.before, url, &self.after].concat().into()
    }
}

fn remove(value: &mut Value, name: &str) {
    if let Some(members) = value.as_object_mut() {
        members.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use reports_core::{
        ConversionErrorKind, PageOrientation, PaperSize,
        problem::{kind_for_status, status_for},
    };

    use super::*;
    use crate::request::{CONVERT_PROPERTIES, MARGIN_PROPERTIES, OPTION_PROPERTIES};

    fn document(gateway: bool, tenant_endpoints: bool, security: Option<Value>) -> Value {
        let parts = Parts {
            gateway,
            tenant_endpoints,
        };
        serde_json::from_slice(&OpenApi::new(parts, security).render("reports:8080")).unwrap()
    }

    fn keys(value: &Value) -> BTreeSet<&str> {
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn the_modes_describe_what_they_serve() {
        let integrated = document(false, false, None);
        assert_eq!(integrated["servers"][0]["url"], "http://reports:8080");
        assert_eq!(integrated["info"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(keys(&integrated["paths"]), ["/convert"].into());
        assert!(
            integrated["paths"]["/convert"]["post"]
                .get("parameters")
                .is_none()
        );
        assert!(integrated.get("security").is_none());

        let gateway = document(true, true, Some(json!({"type": "http"})));
        assert_eq!(
            keys(&gateway["paths"]),
            ["/convert", "/tenants/{tenantId}"].into()
        );
        assert_eq!(
            gateway["paths"]["/convert"]["post"]["parameters"][0]["name"],
            "X-Reports-Tenant"
        );
        assert_eq!(gateway["security"], json!([{"ReportsAuthentication": []}]));
        assert_eq!(
            gateway["components"]["securitySchemes"]["ReportsAuthentication"]["type"],
            "http"
        );
    }

    #[test]
    fn the_schemas_have_exactly_the_properties_the_server_reads() {
        let document = document(false, false, None);
        let schemas = &document["components"]["schemas"];
        for (schema, properties) in [
            ("ConvertRequest", CONVERT_PROPERTIES),
            ("PdfOptionsRequest", OPTION_PROPERTIES),
            ("MarginsRequest", MARGIN_PROPERTIES),
        ] {
            let expected = properties.iter().copied().collect();
            assert_eq!(keys(&schemas[schema]["properties"]), expected, "{schema}");
        }
        let values = |property: &str| {
            schemas["PdfOptionsRequest"]["properties"][property]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values("orientation"),
            PageOrientation::NAMED.map(|(name, _)| name)
        );
        assert_eq!(values("paperSize"), PaperSize::NAMED.map(|(name, _)| name));
    }

    #[test]
    fn every_error_status_names_its_kinds() {
        let document = document(false, false, None);
        let responses = &document["paths"]["/convert"]["post"]["responses"];
        let mut statuses: BTreeSet<String> = ["200".to_owned()].into();
        let kinds = ConversionErrorKind::ALL
            .into_iter()
            .filter(|kind| *kind != ConversionErrorKind::Canceled)
            .map(|kind| (status_for(kind), kind))
            .chain([413, 415, 429].map(|status| (status, kind_for_status(status))));
        for (status, kind) in kinds {
            let response = &responses[status.to_string()];
            let description = response["description"].as_str().unwrap();
            assert!(
                description.contains(&format!("`{kind}`")),
                "{status} {kind}"
            );
            assert_eq!(
                keys(&response["content"]),
                ["application/problem+json"].into()
            );
            statuses.insert(status.to_string());
        }
        assert_eq!(
            keys(responses),
            statuses.iter().map(String::as_str).collect()
        );
        let names =
            &document["components"]["schemas"]["ProblemDetails"]["properties"]["kind"]["enum"];
        assert_eq!(
            *names,
            json!(ConversionErrorKind::ALL.map(ConversionErrorKind::as_str))
        );
        for status in ["429", "503"] {
            assert_eq!(
                responses[status]["headers"]["Retry-After"]["schema"]["type"],
                "integer"
            );
        }
    }
}
