# How the Rust server fits together

[ITERATIONS.md](ITERATIONS.md) says what it is for and by which rules it changes.
[DIFFERENCES.md](DIFFERENCES.md) lists where it differs from the .NET server on purpose. The wire format of
`POST /convert`, its problem kinds, and the settings that both servers have are shared with .NET and with
`Atli.Reports.Client`, so they do not change here alone.

## Crates

| Crate | Holds | May depend on |
| --- | --- | --- |
| `reports-core` | What the others share: a conversion and its options, `Converter`, `HealthCheck`, `Problem`, configuration, `TimeSpan` | none of the others |
| `reports-engine` | Chrome: its processes, DevTools, isolation, queueing, network policy | core |
| `reports-hosting` | Renderer records and their stores, tenant IDs, the provisioning client, and `/convert` as a client writes it | core |
| `reports-gateway` | Which tenant a caller converts for, and the relay to that tenant's renderer | core, hosting |
| `reports-server` | HTTP, authentication, limits, intake, telemetry, startup and shutdown | all of the above |
| `fake-browser`, `overhead-load` | Tools for `bench/`; nothing ships in the server | none |

The arrows point one way: the engine and the gateway know nothing of each other or of the server's requests.

## A request

`http_service.rs` calls the endpoint, and `convert.rs` runs a conversion:

1. **Who** (`security/`): the caller, its limits, and its place among the requests in flight.
2. **For whom**, in gateway mode: `Gateway::admit` returns a converter for one tenant. There is no other way
   to get one, so no conversion lacks a tenant.
3. **What** (`intake.rs`): the request's body becomes a `Document`.
4. **Convert** (`start` in `convert.rs`): the conversion runs as a task that writes chunks into a bounded channel.
   `start` knows of HTTP only the connection that a failure breaks off.
5. **How it ends** (`ending.rs`): the conversion, the deadline, and the response body can each end the response.
   One atomic step decides which of them does, once per request.

The deadline starts before step 1. Dropping the work at any step undoes it: places are leases, given back on drop.
A conversion is not dropped but cancelled, and awaited, because it has a page to give back. The client does not wait for
that: at the deadline it gets its answer, and its places in the limits are free. The engine's slot is not, until the
conversion has unwound, which a browser that hangs draws out.

Everything up to step 4 fails with a `Problem`. Only `problems::respond`, at the edge, makes it a response and
adds the trace ID.

`connection.rs` owns the sockets: the timeouts, the minimum rates, the age at which a connection closes after its
response, and who makes room when there are too many.

## Seams

```rust
// reports-core
pub struct ConvertRequest { pub html: String, pub options: PdfOptions, pub caller: Arc<str> }
pub trait Converter {
    fn convert(&self, request: ConvertRequest, sink: PdfSink, cancel: CancellationToken)
        -> BoxFuture<'static, Result<u64, ConversionError>>;
}

// reports-engine: `Engine` is a `Converter`.
impl EngineOptions { pub fn from_config(config: &Config) -> Result<Self, ConfigError>; }
impl Engine {
    pub fn new(options: EngineOptions) -> Result<Arc<Self>, ConfigError>;
    pub async fn start(&self);       // warms up when configured; a failed launch is not an error
    pub async fn shutdown(&self);    // stops accepting, drains, closes every browser
    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>>;
}

// reports-gateway: `Gateway` is not a `Converter`; `TenantConverter` is.
impl Gateway {
    pub fn from_config(config: &Config) -> Result<Arc<Self>, GatewayError>;
    pub async fn admit(&self, caller: &Caller, headers: &HeaderMap)
        -> Result<(TenantConverter, TenantLease), Problem>;    // keep the lease until the response ends
    pub fn has_tenant_endpoints(&self) -> bool;
    pub async fn delete_tenant(&self, caller: &Caller, tenant_id: &str) -> Result<(), Problem>;
    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>>;
}
```

`caller` is only for taking turns. The engine must not log it or put it into telemetry.

The gateway writes the JSON that the server reads. The names of paper sizes and orientations are in core,
`write_options` takes `PdfOptions` apart without `..`, and a test in `options.rs` reads back what the gateway writes.

## Another way to send a document

An intake is a variant of `Intake` in `intake.rs`:

1. `Intake::of` picks it from the request's head. A type nobody takes is a 415 before authentication.
2. `Intake::read` turns the `Upload` into a `Document`. Read the body through `Upload` alone: it has the size
   limit and the minimum rate. If the new intake does not want the whole body in memory, give `Upload` a second
   way to read, with the same limits.
3. End with `checked`, which holds the rules for every document, however it arrived.

It runs within the deadline and the caller's places, and gets authentication, limits, the audit line, problems, and
streaming without doing anything. Add it to `openapi.json`, to the conformance suite, and to
[DIFFERENCES.md](DIFFERENCES.md). A trait or a registry is worth it only when an intake has to live outside this crate.

A source that is not an HTTP request, such as a queue, calls `start` with a default `ConnectionState`.

## The process

- `main` first makes the process **non-dumpable**. Chrome runs as the same user, and a document that broke out of
  Chrome's sandbox could otherwise read this process's memory and environment, with other callers' documents and
  every credential in the settings. An operator loses core dumps of the server. `gdb`, `strace`, `perf` by process
  ID, and reading `/proc/<pid>/environ`, `maps`, or `smaps_rollup` need `CAP_SYS_PTRACE`, also for the same user and for
  root in a container. `bench/` adds that capability for its memory readings. `/proc/<pid>/stat`, `status`, and
  `cmdline` stay readable, and the pod's metrics use nothing else but the container's cgroup. Chrome's own processes are not affected.
  Whatever starts the server, such as `tini`, has the same environment and needs the same protection: a program that
  its user may run but not read (mode 0711) is not dumpable either, once the container drops its capabilities.
- On the first SIGTERM or SIGINT the server **drains** for `HostOptions:DrainDelay`: it accepts and converts, but
  closes each connection after its response, and `/health/ready` is 503. Liveness stays 200. Then it stops
  accepting and finishes its requests within `HostOptions:ShutdownTimeout`; half a request head gets two seconds.
  Then it closes Chrome, sends its last telemetry, and exits, which has limits of its own: `EXIT_TIMEOUT` in `lib.rs`
  is their sum, 12 seconds. The pod's grace period must cover all three. A second signal ends the drain.

## Conventions

- Edition 2024, Rust 1.100, stable only. `unsafe` is denied; an exception needs a scoped `expect` and a
  `SAFETY` comment, and only where the operating system leaves no other way.
- `./check.sh` passes: format, Clippy with the workspace's pedantic lints, the documentation's links, and all
  tests. An exception to a lint is an `expect` with a reason.
- What two crates depend on has its version in the workspace's `Cargo.toml`; each names the features it uses.
- No `unwrap` or `expect` outside tests, except where failure is impossible and the message says why.
- Dependencies: well-known, maintained crates, with only the features used. TLS is `rustls`. Check the
  current version and API on docs.rs instead of recalling them.
- Telemetry goes through `tracing` with the .NET span, attribute, and event names. The server turns it
  into logs and OTLP.
- Documents, credentials, and URLs never reach a log. So a panic is logged with its place, and with its message
  only if that is a fixed text (`panics.rs`).
- A queue has a limit, or a comment that says what else bounds it.
- Comments say what the code cannot.
- Tests sit with the code. What depends on time runs on tokio's paused clock where it can.

## Working side by side

Several agents can share a checkout.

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
