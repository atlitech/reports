# How the Rust port fits together

Read [EXPERIMENT.md](EXPERIMENT.md) for why this exists. The .NET source is the specification: port its
behaviour, limits, messages, and telemetry names, not its class structure.

## Crates

| Crate | Ports | May depend on |
| --- | --- | --- |
| `reports-core` | Shared types, configuration, `TimeSpan`, problem details | nothing here |
| `reports-engine` | `src/Atli.Reports.Engine` | core |
| `reports-hosting` | The parts of `src/Atli.Reports.Hosting` and `src/Atli.Reports.Client` that gateway mode uses: renderer records and their stores, tenant IDs and prefixes, the provisioning client, the `/convert` wire format | core |
| `reports-gateway` | `src/Atli.Reports.Server/Gateway` | core, hosting |
| `reports-server` | The rest of `src/Atli.Reports.Server` | all of the above |
| `fake-browser` | A DevTools stub for benchmarks and tests | nothing here |

`reports-core` is finished. If it blocks you, make the smallest additive change and report it; do not
change an existing signature.

## Seams

These are the only names the server uses from the other crates. Keep them exactly.

```rust
// reports-engine
pub struct EngineOptions { .. }              // public fields, defaults of ReportsEngineOptions
impl EngineOptions {
    pub fn from_config(config: &Config) -> Result<Self, ConfigError>;  // "ReportsEngine" section, validated
}
pub struct Engine { .. }
impl Engine {
    pub fn new(options: EngineOptions) -> Result<Arc<Self>, ConfigError>;
    pub async fn start(&self);               // warm-up when configured; a failed launch is not an error
    pub async fn shutdown(&self);            // stop accepting, drain, close every browser
    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>>;  // "browser", "conversion_health"
}
impl Converter for Engine { .. }

// reports-gateway
pub struct Gateway { .. }
impl Gateway {
    pub async fn from_config(config: &Config) -> Result<Arc<Self>, GatewayError>;  // "ReportsServer:Gateway"
    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>>;
    /// Runs on /convert after caller admission and before the body is read. The request's extensions
    /// hold `Caller` and `TraceId`. `Ok` carries what must live until the response body ends;
    /// `Err` is the finished response.
    pub async fn admit(&self, parts: &mut http::request::Parts)
        -> Result<TenantLease, http::Response<Bytes>>;
    pub fn has_tenant_endpoints(&self) -> bool;            // Provisioning:Mode=OnDemand
    /// DELETE /tenants/{tenantId}, after authentication and the reports.tenants permission check.
    pub async fn delete_tenant(&self, tenant_id: &str, parts: &http::request::Parts)
        -> http::Response<Bytes>;
}
impl Converter for Gateway { .. }            // reads the tenant from the ConversionContext
```

## Conventions

- Edition 2024, Rust 1.100, stable only. `unsafe` is denied; an exception needs a scoped `allow` and a
  `SAFETY` comment, and only where the operating system leaves no other way.
- `cargo clippy --all-targets` and `cargo fmt --check` are clean, including the pedantic lints the
  workspace enables. A local `allow` needs a reason.
- No `unwrap` or `expect` outside tests, except where failure is impossible and the message says why.
- Dependencies: well-known, maintained crates, with only the features used. TLS is `rustls`. Check the
  current version and API on docs.rs instead of recalling them.
- Telemetry goes through `tracing` with the .NET span, attribute, and event names. The server turns it
  into logs and OTLP.
- Comments say what the code cannot. Port a comment only when its reason still holds in Rust.
- Tests sit with the code. Port the .NET tests that pin behaviour, not those that pin .NET plumbing.

## Working side by side

Several agents share this checkout.

- Edit only the files you own. Never run a formatter or a fix across the workspace: use `-p <crate>`.
- Set `CARGO_TARGET_DIR=$PWD/target-<you>` (ignored by git) and `PATH=$HOME/.cargo/bin:$PATH`, so
  builds do not block each other.
- Add dependencies to your own crate's `Cargo.toml` with explicit versions. Another agent may be
  editing `Cargo.lock` at the same moment; if cargo complains, run the command again.
- Do not commit, stash, switch branches, or touch files outside `rust/` unless your task says so.
- Prefix containers, images, and temporary directories with `rustexp-<you>`, and remove your own when
  you finish. Leave every other container and image alone.
- Do not kill processes by name: other agents run Chrome and servers too. Kill the PIDs you started.
- Keep commands quick: split slow suites into independent parts and run those at the same time, a few
  at once, without dropping any test or check. A script you write to check or measure something should
  finish in about a minute unless a reliable answer needs longer.
