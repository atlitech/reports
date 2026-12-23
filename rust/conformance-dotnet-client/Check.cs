#:project ../../src/Atli.Reports.Client
#:property PublishAot=false

// Converts through Atli.Reports.Client, the library .NET applications use, against the server that run.sh
// starts. It knows only the library's public surface, and compares what an application would see.

using System.Text;
using Atli.Reports.Client;
using Atli.Reports.Engine;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Diagnostics.HealthChecks;

const ConversionErrorKind NoError = (ConversionErrorKind)(-1);
const string Secret = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";
const string Html = "<!DOCTYPE html><title>Größe 😀</title><h1>Hello</h1>";

if (args is not [var server, var broken, var fixtures])
{
  Console.Error.WriteLine("Usage: Check.cs SERVER SERVER_WITHOUT_BROWSER FIXTURES");
  return 64;
}

var failed = 0;
PdfOptions endless = new() { WaitForSignal = "never", WaitTimeout = TimeSpan.FromSeconds(2) };

await using (Client app = new(server, $"app.{Secret}"))
{
  Expect("a document", NoError, await app.ConvertAsync(Html));
  Expect("a document as a stream", NoError, await app.ConvertAsStreamAsync(Html));
  PdfOptions everything = new()
  {
    Orientation = PageOrientation.Landscape,
    PaperSize = new() { Width = 5.5, Height = 7.25 },
    Margins = new()
    {
      Top = 1,
      Bottom = 0.5,
      Left = 0.25,
      Right = 0,
    },
    PrintBackground = false,
    Scale = 1.5,
    HeaderTemplate = "<b>\"é😀\"</b>",
    FooterTemplate = "<i>f</i>",
    DisplayHeaderFooter = true,
    PageRanges = "1",
    PreferCssPageSize = true,
    GenerateTaggedPdf = false,
    WaitForSignal = "ready",
    WaitTimeout = TimeSpan.FromSeconds(10),
  };
  Expect(
    "every option",
    NoError,
    await app.ConvertAsync($"{Html}<script>ready()</script>", everything)
  );
  foreach (var fixture in new[] { "invoice", "assets", "long-table" })
  {
    var html = await File.ReadAllTextAsync(Path.Combine(fixtures, $"{fixture}.html"));
    Expect($"the fixture {fixture}", NoError, await app.ConvertAsync(html));
  }

  Expect("blank HTML", ConversionErrorKind.InvalidRequest, await app.ConvertAsync(" "));
  Expect(
    "an impossible scale",
    ConversionErrorKind.InvalidRequest,
    await app.ConvertAsync(Html, new() { Scale = 9 })
  );
  Expect(
    "a page that is not there",
    ConversionErrorKind.RenderFailed,
    await app.ConvertAsync(Html, new() { PageRanges = "7" })
  );
  Expect(
    "an external image",
    ConversionErrorKind.PolicyDenied,
    await app.ConvertAsync("<img src=\"http://assets.example/a.png\">")
  );
  Expect(
    "a signal that never comes",
    ConversionErrorKind.SignalTimeout,
    await app.ConvertAsync(Html, endless)
  );
  using CancellationTokenSource soon = new(TimeSpan.FromMilliseconds(300));
  Expect(
    "a caller that gives up",
    ConversionErrorKind.Canceled,
    await app.ConvertAsync(Html, endless, soon.Token)
  );
  Expect("each of them in one attempt", app.Attempts == 12, $"{app.Attempts} attempts");
  Expect("the health check", await app.HealthAsync() == HealthStatus.Healthy, "not healthy");
}

await using (Client wrong = new(server, $"app.X{Secret[1..]}"))
{
  Expect("a wrong key", ConversionErrorKind.Unauthorized, await wrong.ConvertAsync(Html));
}

await using (Client reader = new(server, $"reader.{Secret}"))
{
  Expect(
    "a key without the permission",
    ConversionErrorKind.Forbidden,
    await reader.ConvertAsync(Html)
  );
}

// This caller has one second for each request, and one request at a time.
await using (Client hasty = new(server, $"hasty.{Secret}"))
{
  var first = hasty.ConvertAsync(Html, endless);
  await Task.Delay(300);
  Expect("a caller over its limit", ConversionErrorKind.Busy, await hasty.ConvertAsync(Html));
  Expect("a request over its deadline", ConversionErrorKind.Timeout, await first);
}

// The server has one slot and no queue, so while a document waits for its signal, all others get a 503.
await using (Client app = new(server, $"app.{Secret}"))
await using (Client impatient = new(server, $"app.{Secret}", retries: 0))
{
  // The request that ran out of time has its answer before its page is closed. Only then is the slot free: without this
  // the next document could be refused, and come back after the one that is to find the server busy.
  await app.ConvertAsync(Html);
  var holder = app.ConvertAsync(Html, endless);
  await Task.Delay(300);
  Expect(
    "a busy server without retries",
    ConversionErrorKind.Busy,
    await impatient.ConvertAsync(Html)
  );
  var before = app.Attempts;
  Expect("a busy server with retries", NoError, await app.ConvertAsync(Html));
  Expect(
    "the retries",
    app.Attempts - before is >= 2 and <= 4,
    $"{app.Attempts - before} attempts"
  );
  Expect("the document that kept it busy", ConversionErrorKind.SignalTimeout, await holder);
}

await using (Client none = new(broken, $"app.{Secret}", retries: 1))
{
  Expect(
    "a server without a browser",
    ConversionErrorKind.BrowserUnavailable,
    await none.ConvertAsync(Html)
  );
  Expect("its one retry", none.Attempts == 2, $"{none.Attempts} attempts");
  Expect("its health check", await none.HealthAsync() == HealthStatus.Unhealthy, "not unhealthy");
}

await using (Client nobody = new("http://127.0.0.1:9", $"app.{Secret}", retries: 0))
{
  Expect("no server", ConversionErrorKind.BrowserUnavailable, await nobody.ConvertAsync(Html));
}

Console.WriteLine(
  failed == 0 ? "The .NET client works with this server." : $"{failed} checks failed."
);
return failed == 0 ? 0 : 1;

void Expect(string name, object expected, object found)
{
  var good = expected is bool holds ? holds : expected.Equals(((Outcome)found).Kind);
  failed += good ? 0 : 1;
  Console.WriteLine(
    $"{(good ? "ok    " : "WRONG ")} {name}{(good ? "" : expected is bool ? $": {found}" : $": {found}, expected {expected}")}"
  );
}

/// <summary>How a conversion ended: the kind of its error, or none and a whole PDF.</summary>
internal sealed record Outcome(ConversionErrorKind Kind, string Message);

/// <summary>An application with the client registered as its README says, which counts what is sent.</summary>
internal sealed class Client : IAsyncDisposable
{
  private readonly ServiceProvider services;
  private int attempts;

  public Client(string endpoint, string apiKey, int retries = 3)
  {
    ServiceCollection collection = new();
    collection.AddLogging();
    collection
      .AddReportsClient(
        new ReportsClientSettings
        {
          Endpoint = new Uri(endpoint),
          ApiKey = apiKey,
          MaxRetryAttempts = retries,
        }
      )
      .AddHttpMessageHandler(() => new Counter(this));
    services = collection.BuildServiceProvider();
  }

  public int Attempts => attempts;

  public async Task<Outcome> ConvertAsync(
    string html,
    PdfOptions? options = null,
    CancellationToken cancellationToken = default
  )
  {
    using MemoryStream pdf = new();
    var result = await services
      .GetRequiredService<IHtmlToPdfConverter>()
      .ConvertAsync(html, pdf, options, cancellationToken);
    return result.Match(_ => Judge(pdf), error => new Outcome(error.Kind, error.Message));
  }

  public async Task<Outcome> ConvertAsStreamAsync(string html)
  {
    var result = await services.GetRequiredService<IHtmlToPdfConverter>().ConvertAsync(html);
    if (result.TryPickT1(out var error, out var stream))
    {
      return new(error.Kind, error.Message);
    }

    using MemoryStream pdf = new();
    await using (stream)
    {
      await stream.CopyToAsync(pdf);
    }
    return Judge(pdf);
  }

  public async Task<HealthStatus> HealthAsync() =>
    (await services.GetRequiredService<HealthCheckService>().CheckHealthAsync()).Status;

  public ValueTask DisposeAsync() => services.DisposeAsync();

  private static Outcome Judge(MemoryStream pdf)
  {
    var text = Encoding.Latin1.GetString(pdf.ToArray());
    var whole =
      text.StartsWith("%PDF-", StringComparison.Ordinal)
      && text.TrimEnd().EndsWith("%%EOF", StringComparison.Ordinal);
    return new(
      whole ? (ConversionErrorKind)(-1) : ConversionErrorKind.RenderFailed,
      $"{pdf.Length} bytes"
    );
  }

  private sealed class Counter(Client client) : DelegatingHandler
  {
    protected override Task<HttpResponseMessage> SendAsync(
      HttpRequestMessage request,
      CancellationToken cancellationToken
    )
    {
      if (request.Method == HttpMethod.Post)
      {
        Interlocked.Increment(ref client.attempts);
      }
      return base.SendAsync(request, cancellationToken);
    }
  }
}
