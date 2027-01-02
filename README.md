# Atli Reports

Open-source PDF generation for .NET. Atli Reports renders HTML to PDF in a headless Chromium
browser over the Chrome DevTools Protocol, and turns Blazor components into PDF reports.

> [!IMPORTANT]
> Atli Reports 0.28.0 requires .NET 11. When upgrading, replace `BlazorReports` with
> `Atli.Reports.Blazor` and `BlazorReports.Components` with `Atli.Reports.Blazor.Components`.
> See the [0.26 migration guide](docs/migration-0.26.md). For applications still using
> [BlazorReports 0.25.1](https://www.nuget.org/packages/BlazorReports/0.25.1), see the
> [0.25.1 README](https://github.com/atlitech/reports/blob/0.25.1/README.md).

## What's inside

| Component | What it does | How you get it |
| --- | --- | --- |
| [`Atli.Reports.Engine`](src/Atli.Reports.Engine) | Converts HTML to PDF inside a .NET 11 app. One long-lived browser serves all conversions, each in a browser context of its own. Concurrency is bounded and the rest wait in a FIFO queue. The PDF streams out as the browser produces it. Supports JavaScript completion signals, crash recovery, metrics, health checks, and NativeAOT. | [NuGet](https://www.nuget.org/packages/Atli.Reports.Engine) |
| [`Atli.Reports.Client`](src/Atli.Reports.Client) | Implements `IHtmlToPdfConverter` over HTTP for apps that send HTML to a Reports server. | [NuGet](https://www.nuget.org/packages/Atli.Reports.Client) |
| [`Atli.Reports.Blazor`](src/Atli.Reports.Blazor) and [`Atli.Reports.Blazor.Components`](src/Atli.Reports.Blazor.Components) | Turn Blazor components into PDF or HTML reports. Map a component to an HTTP endpoint, or render it from your own code. | NuGet [Blazor](https://www.nuget.org/packages/Atli.Reports.Blazor) and [Components](https://www.nuget.org/packages/Atli.Reports.Blazor.Components) |
| [`Atli.Reports.Blazor.Tailwind`](src/Atli.Reports.Blazor.Tailwind) | Compiles a separate Tailwind v4 stylesheet for each report during build and publish. Includes the standalone compiler integration and report registration helpers. | [NuGet](https://www.nuget.org/packages/Atli.Reports.Blazor.Tailwind) |
| [`Atli.Reports.Blazor.Tailwind.Discovery`](src/Atli.Reports.Blazor.Tailwind.Discovery) | Exports component dependency and class manifests from Razor libraries for automatic nested component discovery. | [Build-only NuGet package](https://www.nuget.org/packages/Atli.Reports.Blazor.Tailwind.Discovery) |
| [The server](rust) | An HTTP service in Rust that converts HTML to PDF at `POST /convert`. Its image includes `chrome-headless-shell`. Up to 0.26.2 it was a .NET service with the same API. | `ghcr.io/atlitech/reports-server:0.28.0` |
| [`Atli.Reports.Provisioner`](src/Atli.Reports.Provisioner) | Creates, updates, and deletes per-tenant renderers in Azure Container Apps Sandboxes. | `ghcr.io/atlitech/reports-provisioner:0.28.0` |
| [`Atli.Reports.Aspire.Hosting`](src/Atli.Reports.Aspire.Hosting) | Runs the Reports server in an Aspire AppHost and configures health checks, telemetry, and the connection string for clients. See the [Aspire guide](docs/aspire.md). | [NuGet](https://www.nuget.org/packages/Atli.Reports.Aspire.Hosting) |
| [`Atli.Reports.Aspire.Hosting.Azure`](src/Atli.Reports.Aspire.Hosting.Azure) | Deploys the gateway, provisioning service, and isolated Azure Sandbox renderers through Aspire, including networking, identities, Key Vault records, and renderer-image preparation. See the [Azure deployment guide](docs/azure-hosted-reports.md). | [NuGet](https://www.nuget.org/packages/Atli.Reports.Aspire.Hosting.Azure) |

Apps using the embedded engine need a Chromium-based browser on the machine that creates the PDF.
Remote clients use the browser bundled with the Reports server image. See [Browser requirements](#browser-requirements).

## Quick start: a Blazor report endpoint

Add the package to an ASP.NET Core project (named `MyReports` here):

```bash
dotnet add package Atli.Reports.Blazor
```

`Program.cs`:

```csharp
using Atli.Reports.Blazor.Extensions;
using MyReports;

var builder = WebApplication.CreateSlimBuilder(args);

builder.Services.AddBlazorReports();

var app = builder.Build();

app.MapBlazorReport<HelloReport, HelloReportData>(); // POST /helloreport

app.Run();
```

`HelloReportData.cs`:

```csharp
namespace MyReports;

public record HelloReportData(string Name);
```

`HelloReport.razor`:

```razor
<h1>Hello, @Data.Name!</h1>

@code {
  [Parameter]
  public required HelloReportData Data { get; set; }
}
```

Run the app and post the report's data as JSON (use the URL `dotnet run` prints):

```bash
curl -X POST http://localhost:5000/helloreport \
  -H "Content-Type: application/json" \
  -d '{"name": "World"}' \
  --output hello.pdf
```

The route is the component's name in lower case. `MapBlazorReport<MyReport>()` maps a report
without data. More in [Blazor reports](#blazor-reports) below.

## Quick start: the engine in a console app or worker

```bash
dotnet add package Atli.Reports.Engine
```

```csharp
using Atli.Reports.Engine;
using Microsoft.Extensions.DependencyInjection;

ServiceCollection services = new();
services.AddReportsEngine();

await using var provider = services.BuildServiceProvider();
var converter = provider.GetRequiredService<IHtmlToPdfConverter>();

await using var file = File.Create("hello.pdf");
var result = await converter.ConvertAsync(
  "<!DOCTYPE html><h1>Hello, PDF</h1>",
  file,
  new PdfOptions { PaperSize = PaperSize.A4 }
);

result.Switch(
  _ => Console.WriteLine("Wrote hello.pdf"),
  error => Console.Error.WriteLine($"{error.Kind}: {error.Message}")
);
```

`IHtmlToPdfConverter` is a thread-safe singleton with two overloads. One streams the PDF into a
`Stream` you pass in, as above. The other returns the PDF as a seekable in-memory `Stream` that
you dispose. Failures come back as a `ConversionError` instead of an exception. Its `Kind` is one
of `InvalidRequest`, `Busy`, `BrowserUnavailable`, `Timeout`, `SignalTimeout`, `RenderFailed`,
`Canceled`, or `PolicyDenied`. Remote conversions can also return `Unauthorized` or `Forbidden`.

The browser starts on the first conversion. It closes when the service provider is disposed, or
when the host stops. In a generic host or ASP.NET Core app, register the engine with
`builder.Services.AddReportsEngine(...)` and inject `IHtmlToPdfConverter`. The host then drains
running conversions on shutdown, and can start the browser early (`Browser:WarmUpOnStartup`).

## Quick start: the server in Docker

Use the 0.28.0 server image with the seccomp profile and credential helper from the same release.
The helper uses OpenSSL to generate a local API key.

```bash
git clone --depth 1 --branch 0.28.0 https://github.com/atlitech/reports.git
cd reports
scripts/create-reports-api-key.sh
docker run --rm -p 127.0.0.1:8080:8080 \
  --security-opt seccomp=deploy/seccomp/chromium.json \
  --env-file .reports-secrets/server.env ghcr.io/atlitech/reports-server:0.28.0
```

The seccomp profile lets Chromium create its sandbox, which Docker's default profile prevents (see
[deploy/seccomp](deploy/seccomp/README.md)). Without it the server stays unready and
`/health/details` says why.

From another terminal in the repository root, convert a document using the generated client credential.

```bash
curl --config .reports-secrets/client.curl -X POST http://localhost:8080/convert \
  -H "Content-Type: application/json" \
  -d '{"html": "<!DOCTYPE html><h1>Hello, PDF</h1>", "options": {"paperSize": "a4"}}' \
  --output hello.pdf
```

To build the server from source, run `docker compose -f deploy/docker-compose.yml up --build`.
Compose uses the same generated credentials.

The options mirror `PdfOptions`: `orientation`, `paperSize` (`letter`, `a4`, `a3`, `legal`),
`margins`, `printBackground`, `scale`, `headerTemplate`, `footerTemplate`, `displayHeaderFooter`,
`pageRanges`, `preferCSSPageSize`, `waitForSignal`, and `waitTimeoutSeconds`. Failures, including
a body the server cannot read, are RFC 9457 problem details with a `kind` member.
`GET /openapi/v1.json` returns the OpenAPI document to callers with `reports.diagnostics` permission.
`GET /health/live` and `GET /health/ready` serve container probes. The image runs as a non-root
user under `tini`, and its browser runs with Chromium's sandbox, which narrows the damage of a
browser bug but does not make the server a boundary for hostile HTML: send it controlled,
application-owned HTML only. Authentication is explicit; the server refuses unconfigured access and blocks document networking by default. See [Security and production deployment](docs/security.md) for credentials, approved assets, limits, and Azure/Kubernetes examples. See
[docs/engine/server.md](docs/engine/server.md) for status codes, configuration, and the image.

## Waiting for JavaScript

By default, the engine prints once the document has fired its `load` event and its web fonts
are ready. A page that renders asynchronously can call a completion signal instead:

```csharp
var result = await converter.ConvertAsync(
  html,
  new PdfOptions { WaitForSignal = "pdfReady", WaitTimeout = TimeSpan.FromSeconds(10) }
);
```

```html
<script>
  drawCharts().then(() => window.pdfReady());
</script>
```

The engine defines `window.pdfReady()` before any of the page's scripts run, without modifying
the HTML, and prints at the moment it is called. A page that does not call it within
`WaitTimeout` (default 30 seconds) fails with `ConversionErrorKind.SignalTimeout`.

- **Server:** send `"options": {"waitForSignal": "pdfReady", "waitTimeoutSeconds": 10}`. A missing
  signal is `422 Unprocessable Content`.
- **Blazor:** set `PdfOptions.WaitForSignal = "reportReady"` (see
  [below](#waiting-for-a-reports-javascript)), and call `blazorReport.completed()` from the report.

The [JavaScript completion signal guide](docs/engine/reactive-signal-approach.md)
explains how the signal works.

## Configuration

The engine reads `ReportsEngineOptions`. Set them in code:

```csharp
services.AddReportsEngine(options =>
{
  options.Browser.ExecutablePath = "/opt/chrome-headless-shell/chrome-headless-shell";
  options.Browser.WarmUpOnStartup = true;
  options.Concurrency.MaxConcurrentConversions = 4;
  options.ConversionTimeout = TimeSpan.FromSeconds(60);
});
```

Or bind them from the `ReportsEngine` configuration section (binding uses the source generator,
so it is safe in trimmed and NativeAOT apps):

```csharp
builder.Services.AddReportsEngine(
  builder.Configuration.GetSection(ReportsEngineOptions.SectionName)
);
```

```json
{
  "ReportsEngine": {
    "Browser": { "WarmUpOnStartup": true },
    "Concurrency": { "MaxConcurrentConversions": 4, "MaxQueueLength": 50 },
    "ConversionTimeout": "00:01:00"
  }
}
```

Configuration is only read when you bind it this way; `AddReportsEngine()` alone, and
`AddBlazorReports()`, use the defaults plus whatever you set in code. Once the section is bound,
environment variables work as usual, with `__` as the separator, for example
`ReportsEngine__Concurrency__MaxConcurrentConversions=4`. The keys below are relative to the
section, and also name the properties to set in code. The most used ones:

| Key | Default | Meaning |
| --- | --- | --- |
| `Browser:ExecutablePath` | found automatically | The browser executable; `chrome-headless-shell` is recommended |
| `Browser:Kind` | `Chrome` | The browser to look for when no path is set (`Chrome` or `Edge`) |
| `Browser:NoSandbox` | `false` | Disable Chromium's sandbox; only for trusted HTML where user namespaces cannot be allowed |
| `Browser:DisableDevShmUsage` | `false` | Use the temporary directory instead of a small `/dev/shm` |
| `Browser:WarmUpOnStartup` | `false` | Start the browser with the host instead of on the first conversion |
| `Browser:CommandTimeout` | `00:00:30` | Time per DevTools command; also bounds the load wait and printing |
| `Browser:IdleTimeout` | infinite | Close the browser after this long without conversions |
| `Browser:MaxConversionsPerProcess` | `1000` | Replace the browser after this many conversions; `0` never |
| `Browser:MaxProcessLifetime` | `01:00:00` | Replace the browser after this long |
| `Concurrency:MaxConcurrentConversions` | processor count, 2 to 8 | Conversions rendering at once |
| `Concurrency:MaxQueueLength` | `100` | Conversions waiting for a turn; beyond that, `Busy` |
| `Concurrency:QueueTimeout` | `00:00:30` | Longest wait for a turn before `Busy` |
| `ConversionTimeout` | infinite | Longest a whole conversion may take, queue wait included |

The [configuration reference](docs/engine/architecture.md#configuration-reference) lists every
key. Invalid values fail with an `OptionsValidationException` that lists every problem, at host
start-up or when the engine is first used.

Document networking is disabled by default in both embedded applications and the server. Inline
assets work without configuration; use an explicit allowlist for external assets (see
[document networking](docs/security.md#document-networking)).

Per-conversion settings live on `PdfOptions`. The defaults print a tagged portrait US Letter page
with 0.4 inch margins and backgrounds. You can set `Orientation`, `PaperSize` (`Letter`, `Legal`, `A4`,
`A3`, or a custom size in inches), `Margins`, `PrintBackground`, `Scale`, `HeaderTemplate`,
`FooterTemplate`, `DisplayHeaderFooter`, `PageRanges`, `PreferCssPageSize`, `GenerateTaggedPdf`,
`WaitForSignal`, and `WaitTimeout`.

**Health checks and metrics.** `AddHealthChecks().AddReportsEngineBrowserCheck()` reports
unhealthy while the browser cannot start; the engine keeps retrying the launch in the background
and the check turns healthy once it succeeds. `.AddReportsEngineConversionCheck()` reports unhealthy when most
recent conversions failed. The engine publishes metrics on the `Atli.Reports.Engine` meter:
conversion duration and outcome, active conversions, queue length and wait, and browser
launches, crashes, and recycles. See
[architecture.md](docs/engine/architecture.md#metrics) for the instrument names.

## Browser requirements

- **Which browser.** Google Chrome or Chromium (`Browser:Kind = Chrome`, the default), or
  Microsoft Edge (`Edge`). The engine looks in the standard install locations on Windows, macOS,
  and Linux. Set `Browser:ExecutablePath` to use any other Chromium-based executable.
- **For throughput, use `chrome-headless-shell`.** It is Chromium's dedicated headless build,
  downloadable from [Chrome for Testing](https://googlechromelabs.github.io/chrome-for-testing/).
  Point `Browser:ExecutablePath` at it; the engine does not find it automatically. In the full
  desktop browser, creating each conversion's browser context is expensive, which caps
  throughput at about 7 conversions a second however many cores there are. `chrome-headless-shell`
  does the same work in a few milliseconds and has no such cap (see
  [the measurements](docs/engine/architecture.md#isolation)). The server image ships it.
- **Linux containers.** Chromium's sandbox needs unprivileged user namespaces. Docker's default
  seccomp profile and Kubernetes' `RuntimeDefault` deny them; run the container with
  [`deploy/seccomp/chromium.json`](deploy/seccomp/README.md), as the server image's examples do.
  Ubuntu 23.10+ hosts also restrict them through AppArmor for processes it does not confine, such
  as Chromium run directly on the host (see
  [Chromium's sandbox](docs/security.md#chromiums-sandbox)). Where they cannot be allowed, set
  `Browser:NoSandbox=true`, which suits trusted HTML only. Set
  `Browser:DisableDevShmUsage=true` where `/dev/shm` is small, as in Docker's 64 MB default.
  Install the fonts your documents use. The server image has Liberation, Noto Color Emoji, and
  fonts for [names in most of the world's scripts](docs/engine/server.md#scripts-and-fonts).

## Performance

The .NET 11 server at commit `05ca8d7` ran sandboxed `chrome-headless-shell` 158.0.8127.91.
We compared it with Gotenberg 9.11.1 on the same Apple M1 Max host using OrbStack. Each
target ran in a fresh container with 2 CPUs and 2 GiB of memory. Quick mode measured
each fixture with 1 and 16 closed-loop clients. The table shows throughput and 95th-percentile
latency at 16 clients.

| Document | Atli PDFs/s | Gotenberg PDFs/s | Atli p95 | Gotenberg p95 |
| --- | ---: | ---: | ---: | ---: |
| One-page invoice | 35.51 | 6.17 | 587 ms | 2,852 ms |
| JavaScript chart | 33.62 | 5.82 | 547 ms | 3,135 ms |
| Two-page report with 11 embedded images | 12.43 | 4.50 | 1,476 ms | 4,009 ms |
| 49-page table | 1.14 | 0.09 | 14,291 ms | 17,347 ms |

Throughput counts valid PDFs over the full measurement, including the time to finish
in-flight requests. Latency covers successful requests. On the 49-page table at 16 clients,
Atli completed 26 of 26 requests. Gotenberg completed 2 of 22, returned HTTP 400 for the
other 20, and its container recorded 22 out-of-memory kills. Its p95 for that row comes
from just two responses. Across all 16 measurements, every successful PDF had the expected
page count. [Quick results and raw data](benchmarks/results/2026-12-01-05ca8d7.md)

These figures describe a single run on a shared host. The October full run used Gotenberg
8.37.0, different browser builds, longer measurement windows and an Atli browser with its
sandbox disabled. Those differences limit comparisons between releases.
[Historical full results](benchmarks/results/2026-10-01-3829bfd.md) ·
[Methodology](benchmarks/README.md#methodology) · [In-process browser measurements](docs/engine/architecture.md#isolation)

## Blazor reports

### Base styles

Point `BaseStylesPath` at a CSS file. Its content is inlined into every report:

```csharp
builder.Services.AddBlazorReports(options =>
{
  options.BaseStylesPath = "wwwroot/styles/base.css";
});
```

### Tailwind CSS 4

The optional package compiles **one stylesheet per report** with the official standalone CLI.
Node and Bun are not required:

```bash
dotnet add package Atli.Reports.Blazor.Tailwind
```

Add `Reports/Invoice.tailwind.css` alongside `Invoice.razor`:

```css
@import "tailwindcss" source(none);
```

Declare its root component in the project file to discover nested components automatically:

```xml
<ItemGroup>
  <AtliTailwind Update="Reports/Invoice.tailwind.css"
                RootComponent="MyApp.Reports.Invoice" />
</ItemGroup>
```

Register the report with its bundle path (relative to the project, without `.tailwind.css`):

```csharp
using Atli.Reports.Blazor.Tailwind;

builder.Services.AddBlazorReports();
// After builder.Build():
app.MapBlazorReport<Invoice>(options => options.UseTailwind("Reports/Invoice"));
```

Normal `dotnet build` and `dotnet publish` compile, minify, and copy the CSS. Each report inlines
its own bundle, including its shared components' classes. The first build downloads the pinned
compiler; deployments need only the generated CSS. Discovery follows nested components and
their rendered class expressions, including supported code-behind helpers. Add explicit `@source`
entries for external class helpers when needed. Referenced Razor libraries opt into the build-only
`Atli.Reports.Blazor.Tailwind.Discovery` package; applications consume their manifests without
requiring their Razor source files. Runtime-selected component types need declared alternatives.

See the [package guide](src/Atli.Reports.Blazor.Tailwind/README.md) for themes, development,
external template projects, and offline builds. The [example](examples/TailwindReportServer)
contains two reports with separate bundles and a shared header. Existing CSS pipelines can
continue using `BaseStylesPath` directly.

### Assets

Files in `AssetsPath` reach reports that inherit `BlazorReportBase` as `data:` URIs in the
`GlobalAssets` dictionary, keyed by file name:

```csharp
builder.Services.AddBlazorReports(options =>
{
  options.AssetsPath = "wwwroot/assets";
});
```

```razor
@inherits Atli.Reports.Blazor.Components.BlazorReportBase

<img src="@GlobalAssets.GetValueOrDefault("logo.png")" alt="Logo" />
```

Styles and assets are read once, when the reports are registered; restart the app to pick up
changes to them.

### PDF and per-report options

`options.PdfOptions` uses the engine's `PdfOptions` directly: orientation, margins and paper size
(in inches), background printing, scale, header/footer templates, page ranges, CSS page sizing,
PDF tagging, and completion signals. For example:

```csharp
using Atli.Reports.Engine;

builder.Services.AddBlazorReports(options =>
{
  options.PdfOptions.PaperSize = PaperSize.A4;
  options.PdfOptions.Margins = new Margins { Top = 0.5, Bottom = 0.5 };
  options.PdfOptions.PrintBackground = true;
});
```

Each mapped or registered report starts with a copy of the global PDF options. Overrides do not
change other reports. Reports can also choose their route and output format:

```csharp
app.MapBlazorReport<HelloReport, HelloReportData>(options =>
{
  options.ReportName = "greeting"; // POST /greeting
  options.PdfOptions.Orientation = PageOrientation.Landscape;
  options.BaseStylesPath = "wwwroot/styles/greeting.css";
});
```

Set `options.OutputFormat = ReportOutputFormat.Html` to return HTML and skip the browser entirely.

### Waiting for a report's JavaScript

A report that renders in JavaScript (a chart library, data fetched in the page) can ask for the
PDF to be printed only once that work is done:

```csharp
app.MapBlazorReport<SalesChart, SalesData>(options =>
{
  options.PdfOptions.WaitForSignal = "reportReady";
  options.PdfOptions.WaitTimeout = TimeSpan.FromSeconds(10);
});
```

```razor
<div id="chart"></div>

<script>
  drawChart(document.getElementById("chart")).then(function () {
    blazorReport.completed();
  });
</script>
```

Set the same properties on `AddBlazorReports(options => options.PdfOptions...)` to make
them the default for every report. A report that does not call `blazorReport.completed()` within
`WaitTimeout` (default 30 seconds) fails with `504 Gateway Timeout`.
[`examples/SimpleReportServer`](examples/SimpleReportServer) includes such a report.

### Errors, OpenAPI, and authorization

When a report fails before any of it was sent, the endpoint answers with problem details. The
status depends on the cause: 400 for an invalid request, 503 when the engine is busy or the
browser is unavailable, 504 for timeouts, 422 for denied document networking, and 500 for rendering
failures or an upstream service credential problem. Problem details include a structured `kind`. A failure after part
of the PDF was sent aborts the response, so a client never mistakes a truncated PDF for a
complete one.

`MapBlazorReport` returns a `RouteHandlerBuilder`, so report endpoints work like any other
Minimal API endpoint: add `.RequireAuthorization()`, filters, or OpenAPI metadata. Endpoints
describe their request body and responses to OpenAPI (`builder.Services.AddOpenApi()` and
`app.MapOpenApi()`).

### Rendering a report from your own code

Register the report without an endpoint, and generate it through `IReportService`:

```csharp
app.RegisterBlazorReport<HelloReport>();
```

```csharp
var report = reportService.GetReportByName("HelloReport")!;

await using var file = File.Create("hello.pdf");
var result = await reportService.GenerateReport(file, report, new HelloReportData("World"));

if (result.TryPickT1(out var error, out _))
{
  Console.Error.WriteLine($"{error.Kind}: {error.Message}");
}
```

Generation writes to a caller-owned `Stream`; the service does not flush or dispose it. When
using `pipeWriter.AsStream(leaveOpen: true)`, the caller also owns completion of the pipe writer.

### Configuring the engine

`AddBlazorReports` registers the engine. To configure it, also call `AddReportsEngine`, before or
after `AddBlazorReports`:

```csharp
builder.Services.AddBlazorReports();
builder.Services.AddReportsEngine(
  builder.Configuration.GetSection(ReportsEngineOptions.SectionName)
);
```

## Documentation and examples

- [Engine architecture](docs/engine/architecture.md): browser lifecycle, isolation, concurrency,
  streaming, metrics, and the configuration reference
- [Server](docs/engine/server.md): the HTTP API, status codes, and the container image
- [Aspire](docs/aspire.md): run the server from an AppHost and convert from your apps through
  `Atli.Reports.Client`, locally and deployed
- [JavaScript completion signals](docs/engine/reactive-signal-approach.md)
- [Benchmarks](benchmarks/README.md)
- [Hosted renderer design](docs/hosted-renderers.md)
- [Isolated renderer experiment](docs/isolated-workers.md)
- [Tailwind component discovery architecture](docs/tailwind-component-discovery.md): automatic
  nested component discovery, manifest contracts and the remaining roadmap
- [`examples/SimpleReportServer`](examples/SimpleReportServer): reports with and without data,
  HTML output, and a report that waits for its JavaScript
- [`examples/RemoteReportServer`](examples/RemoteReportServer): an app with no browser of its own. It
  renders Blazor reports and converts any HTML on the reports server through `Atli.Reports.Client`;
  the reference consumer for [Aspire](docs/aspire.md)
- [`examples/TailwindReportServer`](examples/TailwindReportServer): two reports with separate Tailwind
  CSS 4 bundles and a shared header
- [`examples/ExampleTemplates`](examples/ExampleTemplates): shared report components, including a
  header that repeats on every page

## Run it locally

An [Aspire](https://aspire.dev) AppHost, [`examples/Atli.Reports.AppHost`](examples/Atli.Reports.AppHost),
runs the server and the examples together, with their logs, traces, and metrics (the engine's
included) in the Aspire dashboard. You need the .NET 11 SDK, version 17 of the
[Aspire CLI](https://aspire.dev/get-started/install-cli/), Docker, and Chrome or Chromium.
The first Tailwind build downloads its standalone compiler. From the repository root:

```bash
aspire start   # builds and starts everything in the background, and prints the dashboard URL
aspire stop
```

| Resource | What it is |
| --- | --- |
| `reports-server` | The server in a container built from its Dockerfile, with a generated development API key wired to the remote example and dashboard test command. Direct conversions require that key; OpenAPI requires a separate diagnostics permission. The first build compiles the server and downloads `chrome-headless-shell`, so it takes a few minutes. |
| `remote-report-server` | [`examples/RemoteReportServer`](examples/RemoteReportServer), which converts on `reports-server` and starts no browser; `POST /reports/reportwithrepeatingheaderperpage` and `POST /html-to-pdf` with `{"html": "..."}` |
| `simple-report-server` | [`examples/SimpleReportServer`](examples/SimpleReportServer); `POST /reports/helloreport` and the other requests in its [`ReportServer.http`](examples/SimpleReportServer/ReportServer.http), and the dashboard links its OpenAPI document |
| `tailwind-report-server` | [`examples/TailwindReportServer`](examples/TailwindReportServer); `POST /reports/reportwithtailwind` and `POST /reports/summaryreport`. Report CSS compiles during the .NET build. |

Ports are assigned when the AppHost starts; the dashboard and `aspire describe` list each
resource's URLs. The examples run the engine in-process with the Chrome or Chromium installed on
your machine. To use another browser, such as `chrome-headless-shell`, pass its path:
`aspire start -- --ReportsEngine:Browser:ExecutablePath=/path/to/chrome-headless-shell`. Both
settings can also live in the AppHost's `appsettings.json` or user secrets.

### End-to-end tests

[`tests/Atli.Reports.AppHost.Tests`](tests/Atli.Reports.AppHost.Tests) starts the same AppHost with
`Aspire.Hosting.Testing`, waits for the resources to turn healthy, and checks that the server, the
remote example, and the in-process examples each return a PDF, and that the remote example starts no
browser. It needs what `aspire start` needs except the Aspire CLI: without one, building the AppHost
fetches the CLI release that matches its SDK with `dnx`, for the orchestrator. The solution leaves the
project out of its build, so a plain `dotnet test` skips it. From the repository root:

```bash
dotnet test --project tests/Atli.Reports.AppHost.Tests
```

The first run builds the server image and takes a few minutes. Each resource's console output goes
to `artifacts/bin/Atli.Reports.AppHost.Tests/debug/TestResults/resource-logs`. CI runs the tests in
[`aspire-e2e.yml`](.github/workflows/aspire-e2e.yml).

## History

The project started as **BlazorReports**, which turned Blazor components into PDF reports and was
published on NuGet as `BlazorReports` and `BlazorReports.Components` up to version 0.25.1. It is
now **Atli Reports**. The Blazor packages are renamed `Atli.Reports.Blazor` and
`Atli.Reports.Blazor.Components`. They run on `Atli.Reports.Engine`, a standalone HTML-to-PDF
engine. The server ran on it too, until it was rewritten in Rust for 0.27.

## Contributing

Issues and pull requests are welcome at
[github.com/atlitech/reports](https://github.com/atlitech/reports). To build and test:

```bash
dotnet tool restore
dotnet build
dotnet test                  # integration tests need Chrome or Chromium installed
dotnet test --project tests/Atli.Reports.AppHost.Tests   # end to end; also needs Docker
dotnet test --project tests/Atli.Reports.Tailwind.Tests  # packed consumer build/publish checks
dotnet csharpier check .     # the formatting gate CI runs; `dotnet csharpier format .` fixes it
```

The [dev container](.devcontainer) comes with the .NET SDK, `chrome-headless-shell`, Node, and
Bun.

## License

Apache License 2.0. See [LICENSE](LICENSE).
