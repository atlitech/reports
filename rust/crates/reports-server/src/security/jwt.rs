//! Bearer tokens, validated with the keys the identity provider publishes.

use std::{
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use http::{HeaderMap, header};
use jsonwebtoken::{
    AlgorithmFamily, DecodingKey, Header, Validation, decode, decode_header,
    errors::ErrorKind,
    jwk::{Jwk, PublicKeyUse},
};
use reports_core::Caller;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::{options::JwtOptions, valid_identifier};

/// How long provider metadata is used before it is read again, in the background.
const REFRESH_AFTER: Duration = Duration::from_hours(12);
/// The least time between refreshes that an unknown signing key asks for, so that forged tokens
/// cannot make the server hammer the provider.
const FORCED_REFRESH_INTERVAL: Duration = Duration::from_mins(5);
const CLOCK_SKEW_SECONDS: u64 = 30;

/// Fetches identity metadata.
pub trait MetadataSource: Send + Sync + 'static {
    fn fetch(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>, String>>;
}

/// The network, over HTTPS only, redirects included.
#[derive(Default)]
pub(crate) struct HttpsMetadata(std::sync::OnceLock<reqwest::Client>);

impl HttpsMetadata {
    const MAX_BYTES: usize = 10 * 1024 * 1024;

    fn client(&self) -> Result<reqwest::Client, String> {
        if let Some(client) = self.0.get() {
            return Ok(client.clone());
        }
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(Duration::from_mins(1))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(self.0.get_or_init(|| client).clone())
    }
}

impl MetadataSource for HttpsMetadata {
    fn fetch(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>, String>> {
        let client = self.client();
        Box::pin(async move {
            let fetch = async {
                let mut response = client?.get(url).send().await?.error_for_status()?;
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    if body.len() + chunk.len() > Self::MAX_BYTES {
                        return Err("the response is too large".into());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(body)
            };
            fetch.await.map_err(|error| error.to_string())
        })
    }
}

/// What the provider published: its issuer name and signing keys.
struct Provider {
    issuer: String,
    keys: Vec<SigningKey>,
    fetched: Instant,
}

struct SigningKey {
    id: Option<String>,
    key: DecodingKey,
}

struct Shared {
    metadata_url: String,
    source: Arc<dyn MetadataSource>,
    provider: RwLock<Option<Arc<Provider>>>,
    /// Held while fetching, so requests share one fetch. The time of the last forced refresh.
    fetching: Mutex<Option<Instant>>,
}

pub(super) struct JwtBearer {
    audience: String,
    caller_claim: String,
    permission_claim: String,
    shared: Arc<Shared>,
}

enum Invalid {
    /// The keys or the issuer do not match; newer metadata might.
    Provider,
    Token,
}

impl JwtBearer {
    pub(super) fn new(options: &JwtOptions, source: Arc<dyn MetadataSource>) -> Self {
        let authority = options.authority.trim_end_matches('/');
        Self {
            audience: options.audience.clone(),
            caller_claim: options.caller_id_claim_type.clone(),
            permission_claim: options.permission_claim_type.clone(),
            shared: Arc::new(Shared {
                metadata_url: format!("{authority}/.well-known/openid-configuration"),
                source,
                provider: RwLock::new(None),
                fetching: Mutex::new(None),
            }),
        }
    }

    pub(super) async fn authenticate(&self, headers: &HeaderMap) -> Option<Caller> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let value = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        let (scheme, token) = value.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") {
            return None;
        }
        let token = token.trim();
        // A token that is not one costs no metadata request.
        let header = decode_header(token).ok()?;
        let provider = self.shared.provider().await?;
        let claims = match self.validate(token, &header, &provider) {
            Ok(claims) => claims,
            Err(Invalid::Token) => return None,
            Err(Invalid::Provider) => {
                let provider = self.shared.newer_than(&provider).await?;
                self.validate(token, &header, &provider).ok()?
            }
        };
        self.caller(&claims)
    }

    fn validate(
        &self,
        token: &str,
        header: &Header,
        provider: &Provider,
    ) -> Result<Map<String, Value>, Invalid> {
        let family = header.alg.family();
        let usable = |key: &&SigningKey| key.key.family() == family;
        let named = |key: &&SigningKey| header.kid.is_some() && key.id == header.kid;
        let mut keys: Vec<_> = provider.keys.iter().filter(usable).filter(named).collect();
        if keys.is_empty() {
            // Without a key ID that matches, any of the provider's keys may have signed it.
            keys = provider.keys.iter().filter(usable).collect();
        }

        let mut validation = Validation::new(header.alg);
        validation.leeway = CLOCK_SKEW_SECONDS;
        validation.validate_nbf = true;
        validation.set_required_spec_claims(&["exp", "aud", "iss"]);
        validation.set_audience(&[&self.audience]);
        validation.set_issuer(&[&provider.issuer]);
        for key in keys {
            match decode(token, &key.key, &validation) {
                Ok(data) => return Ok(data.claims),
                Err(error) => match error.kind() {
                    ErrorKind::InvalidSignature => {}
                    ErrorKind::InvalidIssuer => return Err(Invalid::Provider),
                    _ => return Err(Invalid::Token),
                },
            }
        }
        Err(Invalid::Provider)
    }

    /// The caller the token names. Only the configured claims matter; whatever else the token
    /// claims is dropped here.
    fn caller(&self, claims: &Map<String, Value>) -> Option<Caller> {
        let [caller] = claim_values(claims, &self.caller_claim).try_into().ok()?;
        if !valid_identifier(&caller) {
            return None;
        }
        let issuer = claims.get("iss").and_then(Value::as_str)?;
        let mut permissions = claim_values(claims, &self.permission_claim);
        if matches!(self.permission_claim.as_str(), "scope" | "scp") {
            permissions = permissions
                .iter()
                .flat_map(|value| value.split(' '))
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect();
        }
        Some(Caller {
            partition: format!("{issuer}\n{caller}").into(),
            id: caller.into(),
            permissions: permissions.into(),
        })
    }
}

/// A claim's values as text: one per array item, as .NET turns a token into claims.
fn claim_values(claims: &Map<String, Value>, name: &str) -> Vec<String> {
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    match claims.get(name) {
        None => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(text).collect(),
        Some(value) => vec![text(value)],
    }
}

impl Shared {
    fn current(&self) -> Option<Arc<Provider>> {
        self.provider
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The provider's metadata. The first request waits for it; later ones use what there is while
    /// an old copy is refreshed in the background.
    async fn provider(self: &Arc<Self>) -> Option<Arc<Provider>> {
        if let Some(provider) = self.current() {
            if provider.fetched.elapsed() >= REFRESH_AFTER {
                let shared = Arc::clone(self);
                tokio::spawn(async move {
                    if let Ok(_fetching) = shared.fetching.try_lock() {
                        shared.fetch().await;
                    }
                });
            }
            return Some(provider);
        }
        let _fetching = self.fetching.lock().await;
        match self.current() {
            Some(provider) => Some(provider),
            None => self.fetch().await,
        }
    }

    /// Metadata fetched after `used`, reading it again unless that happened recently.
    async fn newer_than(&self, used: &Arc<Provider>) -> Option<Arc<Provider>> {
        let mut last_forced = self.fetching.lock().await;
        if let Some(provider) = self.current()
            && !Arc::ptr_eq(&provider, used)
        {
            return Some(provider);
        }
        if last_forced.is_some_and(|at| at.elapsed() < FORCED_REFRESH_INTERVAL) {
            return None;
        }
        *last_forced = Some(Instant::now());
        self.fetch().await
    }

    async fn fetch(&self) -> Option<Arc<Provider>> {
        match self.read_provider().await {
            Ok(provider) => {
                let provider = Arc::new(provider);
                *self
                    .provider
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&provider));
                Some(provider)
            }
            Err(error) => {
                tracing::debug!(
                    target: "Microsoft.AspNetCore.Authentication.JwtBearer.JwtBearerHandler",
                    "Identity metadata could not be read from {}: {error}",
                    self.metadata_url
                );
                None
            }
        }
    }

    async fn read_provider(&self) -> Result<Provider, String> {
        let discovery = self.fetch_json(self.metadata_url.clone()).await?;
        let text = |name: &str| {
            discovery
                .get(name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("the metadata has no {name}"))
        };
        let (issuer, keys_url) = (text("issuer")?, text("jwks_uri")?);
        let keys = self.fetch_json(keys_url).await?;
        let keys = keys.get("keys").and_then(Value::as_array);
        Ok(Provider {
            issuer,
            keys: keys.into_iter().flatten().filter_map(signing_key).collect(),
            fetched: Instant::now(),
        })
    }

    async fn fetch_json(&self, url: String) -> Result<Value, String> {
        let body = self.source.fetch(url).await?;
        serde_json::from_slice(&body).map_err(|error| error.to_string())
    }
}

/// An RSA or elliptic-curve signing key. Others, a shared secret above all, are ignored: a
/// published secret is none.
fn signing_key(value: &Value) -> Option<SigningKey> {
    let jwk: Jwk = serde_json::from_value(value.clone()).ok()?;
    if !matches!(
        jwk.common.public_key_use,
        None | Some(PublicKeyUse::Signature)
    ) {
        return None;
    }
    let key = DecodingKey::from_jwk(&jwk).ok()?;
    matches!(key.family(), AlgorithmFamily::Rsa | AlgorithmFamily::Ec).then_some(SigningKey {
        id: jwk.common.key_id,
        key,
    })
}
