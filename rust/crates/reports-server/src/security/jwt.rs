//! Bearer tokens, validated with the keys the identity provider publishes.

use std::{
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures_util::{
    FutureExt as _,
    future::{BoxFuture, Shared},
};
use http::{HeaderMap, header};
use jsonwebtoken::{
    AlgorithmFamily, DecodingKey, Header, Validation, decode, decode_header,
    errors::ErrorKind,
    jwk::{Jwk, PublicKeyUse},
};
use reports_core::Caller;
use serde_json::{Map, Value};
use tokio::time::Instant;

use super::{options::JwtOptions, valid_identifier};

/// How long provider metadata is used before it is read again, in the background.
const REFRESH_AFTER: Duration = Duration::from_hours(12);
/// The least time between refreshes that an unknown signing key asks for, so that forged tokens
/// cannot make the server hammer the provider.
const FORCED_REFRESH_INTERVAL: Duration = Duration::from_mins(5);
/// How long reading the provider's metadata may take, both documents together.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a failed fetch answers for the next ones, so that an unreachable provider costs most
/// requests no wait.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const CLOCK_SKEW_SECONDS: u64 = 30;

/// Not ASP.NET Core's category, which is silent at the default level.
const LOG_TARGET: &str = "Atli.Reports.Server.Security.JwtBearer";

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
            fetch.await.map_err(|error| with_causes(&*error))
        })
    }
}

/// The error and what caused it: DNS, a refused connection, and TLS all look the same without.
fn with_causes(error: &dyn std::error::Error) -> String {
    let causes = std::iter::successors(error.source(), |error| error.source());
    causes.fold(error.to_string(), |text, cause| format!("{text}: {cause}"))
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

struct Metadata {
    url: String,
    source: Arc<dyn MetadataSource>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    provider: Option<Arc<Provider>>,
    /// The fetch under way, which everybody who needs one waits for.
    fetch: Option<Fetch>,
    failed: Option<Instant>,
    /// The last refresh that an unknown signing key asked for.
    forced: Option<Instant>,
}

type Fetch = Shared<BoxFuture<'static, Option<Arc<Provider>>>>;

pub(super) struct JwtBearer {
    audience: String,
    caller_claim: String,
    permission_claim: String,
    metadata: Arc<Metadata>,
}

/// Why a token is refused, for the log.
type Reason = &'static str;

enum Invalid {
    /// The keys or the issuer do not match; newer metadata might.
    Provider(Reason),
    Token(Reason),
}

impl JwtBearer {
    pub(super) fn new(options: &JwtOptions, source: Arc<dyn MetadataSource>) -> Self {
        let authority = options.authority.trim_end_matches('/');
        Self {
            audience: options.audience.clone(),
            caller_claim: options.caller_id_claim_type.clone(),
            permission_claim: options.permission_claim_type.clone(),
            metadata: Arc::new(Metadata {
                url: format!("{authority}/.well-known/openid-configuration"),
                source,
                state: Mutex::default(),
            }),
        }
    }

    pub(super) async fn authenticate(&self, headers: &HeaderMap) -> Option<Caller> {
        // Only the log says why; the client hears the same whatever it was.
        self.check(headers)
            .await
            .inspect_err(|why| {
                tracing::info!(
                    target: LOG_TARGET,
                    event_id = 7,
                    "Bearer was not authenticated. Failure message: {why}"
                );
            })
            .ok()
    }

    async fn check(&self, headers: &HeaderMap) -> Result<Caller, Reason> {
        const NO_TOKEN: Reason = "The request has no single bearer token.";
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let value = values.next().and_then(|value| value.to_str().ok());
        if values.next().is_some() {
            return Err(NO_TOKEN);
        }
        let (scheme, token) = value
            .and_then(|value| value.split_once(' '))
            .ok_or(NO_TOKEN)?;
        if !scheme.eq_ignore_ascii_case("Bearer") {
            return Err(NO_TOKEN);
        }
        let token = token.trim();
        // A token that is not one costs no metadata request.
        let header = decode_header(token).map_err(|_| "The token is malformed.")?;
        let provider = self.metadata.provider().await;
        let provider = provider.ok_or("The identity provider's metadata is not available.")?;
        let claims = match self.validate(token, &header, &provider) {
            Ok(claims) => claims,
            Err(Invalid::Token(reason)) => return Err(reason),
            Err(Invalid::Provider(reason)) => {
                let provider = self.metadata.newer_than(&provider).await.ok_or(reason)?;
                self.validate(token, &header, &provider)
                    .map_err(|(Invalid::Provider(reason) | Invalid::Token(reason))| reason)?
            }
        };
        self.caller(&claims)
            .ok_or("The token does not name one valid caller.")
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
                    ErrorKind::InvalidIssuer => {
                        return Err(Invalid::Provider("The token is from another issuer."));
                    }
                    kind => return Err(Invalid::Token(reason_for(kind))),
                },
            }
        }
        Err(Invalid::Provider(
            "None of the identity provider's keys signed the token.",
        ))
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

const fn reason_for(kind: &ErrorKind) -> Reason {
    match kind {
        ErrorKind::ExpiredSignature => "The token has expired, or the clocks differ.",
        ErrorKind::ImmatureSignature => "The token is not valid yet, or the clocks differ.",
        ErrorKind::InvalidAudience => "The token is for another audience.",
        ErrorKind::MissingRequiredClaim(_) => "The token lacks its expiry, audience, or issuer.",
        _ => "The token is invalid.",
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

impl Metadata {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The provider's metadata. The first requests wait for it; later ones use what there is while an
    /// old copy is refreshed in the background.
    async fn provider(self: &Arc<Self>) -> Option<Arc<Provider>> {
        let fetch = {
            let mut state = self.state();
            match state.provider.clone() {
                None => self.fetch(&mut state)?,
                Some(provider) => {
                    if provider.fetched.elapsed() >= REFRESH_AFTER {
                        let _ = self.fetch(&mut state);
                    }
                    return Some(provider);
                }
            }
        };
        fetch.await
    }

    /// Metadata fetched after `used`, reading it again unless that happened recently.
    async fn newer_than(self: &Arc<Self>, used: &Arc<Provider>) -> Option<Arc<Provider>> {
        let fetch = {
            let mut state = self.state();
            if let Some(provider) = &state.provider
                && !Arc::ptr_eq(provider, used)
            {
                return Some(Arc::clone(provider));
            }
            let recently = |at: Instant| at.elapsed() < FORCED_REFRESH_INTERVAL;
            if state.fetch.is_none() && state.forced.is_some_and(recently) {
                return None;
            }
            let fetch = self.fetch(&mut state)?;
            state.forced = Some(Instant::now());
            fetch
        };
        fetch.await
    }

    /// The fetch under way, or a new one unless the last has just failed. It runs as a task, outside
    /// the request that happens to start it, and goes on when that request ends.
    fn fetch(self: &Arc<Self>, state: &mut State) -> Option<Fetch> {
        if let Some(fetch) = &state.fetch {
            return Some(fetch.clone());
        }
        if state.failed.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
            return None;
        }
        let metadata = Arc::clone(self);
        let task = tokio::spawn(async move {
            let read = tokio::time::timeout(FETCH_TIMEOUT, metadata.read_provider());
            // A panic must not leave the fetch under way for ever.
            let result = match AssertUnwindSafe(read).catch_unwind().await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(format!("no answer within {} s", FETCH_TIMEOUT.as_secs())),
                Err(_) => Err("reading it failed unexpectedly".into()),
            };
            metadata.fetched(result)
        });
        let fetch = task.map(|joined| joined.ok().flatten()).boxed().shared();
        state.fetch = Some(fetch.clone());
        Some(fetch)
    }

    fn fetched(&self, result: Result<Provider, String>) -> Option<Arc<Provider>> {
        let mut state = self.state();
        state.fetch = None;
        match result {
            Ok(provider) => {
                state.failed = None;
                state.provider = Some(Arc::new(provider));
                state.provider.clone()
            }
            Err(error) => {
                state.failed = Some(Instant::now());
                state.forced = None;
                tracing::warn!(
                    target: "Microsoft.AspNetCore.Authentication.JwtBearer.JwtBearerHandler",
                    "Identity metadata could not be read from {}: {error}. The next attempt is in {} s at the earliest.",
                    self.url,
                    RETRY_AFTER.as_secs()
                );
                None
            }
        }
    }

    async fn read_provider(&self) -> Result<Provider, String> {
        let discovery = self.fetch_json(self.url.clone()).await?;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    use super::*;

    /// A provider that answers after `delay`, and may be down.
    struct Source {
        delay: Duration,
        down: bool,
        fetches: AtomicU32,
    }

    impl MetadataSource for Source {
        fn fetch(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>, String>> {
            let (delay, down) = (self.delay, self.down);
            if url.ends_with("openid-configuration") {
                self.fetches.fetch_add(1, SeqCst);
            }
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                if down {
                    return Err("connection refused".into());
                }
                Ok(br#"{"issuer":"i","jwks_uri":"https://i/keys","keys":[]}"#.to_vec())
            })
        }
    }

    fn metadata(delay: Duration, down: bool) -> (Arc<Metadata>, Arc<Source>) {
        let source = Arc::new(Source {
            delay,
            down,
            fetches: AtomicU32::new(0),
        });
        let metadata = Metadata {
            url: "https://i/.well-known/openid-configuration".into(),
            source: Arc::clone(&source) as _,
            state: Mutex::default(),
        };
        (Arc::new(metadata), source)
    }

    /// Asks 40 times at once. Returns how many got the metadata, and how long all of them took.
    async fn ask(metadata: &Arc<Metadata>) -> (usize, Duration) {
        let started = Instant::now();
        let asked = (0..40).map(|_| metadata.provider());
        let answers = futures_util::future::join_all(asked).await;
        (answers.iter().flatten().count(), started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn everybody_waits_for_the_same_fetch() {
        let (metadata, source) = metadata(Duration::from_secs(3), false);
        assert_eq!(ask(&metadata).await, (40, Duration::from_secs(6)));
        assert_eq!(ask(&metadata).await, (40, Duration::ZERO));
        assert_eq!(source.fetches.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_provider_is_asked_again_only_after_a_pause() {
        // One that refuses after 3 s, and one that never answers.
        for (delay, down, waited) in [(3, true, 3), (3600, false, 10)] {
            let (metadata, source) = metadata(Duration::from_secs(delay), down);
            let waited = Duration::from_secs(waited);
            assert_eq!(ask(&metadata).await, (0, waited));
            tokio::time::advance(Duration::from_millis(4999)).await;
            assert_eq!(ask(&metadata).await, (0, Duration::ZERO));
            assert_eq!(source.fetches.load(SeqCst), 1);
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(ask(&metadata).await, (0, waited));
            assert_eq!(source.fetches.load(SeqCst), 2);
        }
    }

    /// The first request starts the fetch, but does not own it.
    #[tokio::test(start_paused = true)]
    async fn a_fetch_outlives_the_request_that_started_it() {
        let (metadata, source) = metadata(Duration::from_secs(3), false);
        let first = tokio::time::timeout(Duration::from_secs(1), metadata.provider());
        assert!(first.await.is_err());
        assert_eq!(ask(&metadata).await, (40, Duration::from_secs(5)));
        assert_eq!(source.fetches.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn old_metadata_serves_while_it_is_refreshed() {
        let (metadata, source) = metadata(Duration::from_secs(1), false);
        let first = metadata.provider().await.unwrap();
        tokio::time::advance(REFRESH_AFTER).await;
        assert!(Arc::ptr_eq(&metadata.provider().await.unwrap(), &first));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!Arc::ptr_eq(&metadata.provider().await.unwrap(), &first));
        assert_eq!(source.fetches.load(SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_keys_force_a_refresh_only_now_and_then() {
        let (metadata, source) = metadata(Duration::ZERO, false);
        let first = metadata.provider().await.unwrap();
        let second = metadata.newer_than(&first).await.unwrap();
        assert!(metadata.newer_than(&second).await.is_none());
        assert_eq!(source.fetches.load(SeqCst), 2);
        tokio::time::advance(FORCED_REFRESH_INTERVAL).await;
        assert!(metadata.newer_than(&second).await.is_some());
        assert_eq!(source.fetches.load(SeqCst), 3);
    }
}
