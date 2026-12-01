using System.Diagnostics;
using System.Text.Json.Nodes;
using Atli.Reports.Engine;
using Atli.Reports.Engine.Chromium.Browser;
using Atli.Reports.Engine.Diagnostics;
using Atli.Reports.Engine.Tests.Support;
using Microsoft.Extensions.DependencyInjection;

if (
  args is not [("idle" or "active" or "recycle") and var scenario, var executable]
  || !Path.IsPathFullyQualified(executable)
)
{
  Console.Error.WriteLine("Usage: ChromiumCrashHost idle|active|recycle <absolute-browser-path>");
  return 2;
}

// The observer can put this host in a Windows job before the Engine starts any children.
if (Console.ReadLine() != "start")
{
  throw new InvalidOperationException("Expected the observer's start command.");
}

ServiceCollection services = new();
services.AddReportsEngine(options =>
{
  options.Browser.ExecutablePath = executable;
  if (scenario == "recycle")
  {
    // The first conversion prints. The held second conversion retires its browser.
    options.Browser.MaxConversionsPerProcess = 2;
  }
});
await using var provider = services.BuildServiceProvider();
var browsers = provider.GetRequiredService<BrowserManager>();
var converter = provider.GetRequiredService<IHtmlToPdfConverter>();
await browsers.WarmUpAsync(CancellationToken.None);
var first = ReportCurrentBrowser(browsers);
await RenderAsync(converter);

using CancellationTokenSource stop = new();
Task? held = null;
try
{
  if (scenario != "idle")
  {
    // The Engine opens its page-wait span only after installing the signal and setting the HTML.
    TaskCompletionSource waiting = new(TaskCreationOptions.RunContinuationsAsynchronously);
    using ActivityListener listener = new()
    {
      ShouldListenTo = source => source.Name == ReportsEngineTelemetry.ActivitySourceName,
      Sample = (ref ActivityCreationOptions<ActivityContext> _) => ActivitySamplingResult.AllData,
      ActivityStarted = activity =>
      {
        if (activity.OperationName == EngineActivities.Spans.PageWait)
        {
          waiting.TrySetResult();
        }
      },
    };
    ActivitySource.AddActivityListener(listener);
    held = HoldConversionAsync(converter, stop.Token);
    var reachedWaitOrFailed = await Task.WhenAny(waiting.Task, held)
      .WaitAsync(TimeSpan.FromSeconds(60));
    await reachedWaitOrFailed;

    if (scenario == "recycle")
    {
      await browsers.WarmUpAsync(CancellationToken.None);
      var next = ReportCurrentBrowser(browsers);
      await RenderAsync(converter);
      if (first.ProcessId == next.ProcessId || !first.IsAlive || !next.IsAlive)
      {
        throw new InvalidOperationException("Expected two live browser generations.");
      }
    }
  }

  if (!first.IsAlive || held is { IsCompleted: true })
  {
    throw new InvalidOperationException($"The browser did not reach the {scenario} scenario.");
  }

  Console.WriteLine("""{"event":"ready"}""");
  while (true)
  {
    var command = Task.Run(Console.ReadLine);
    if (held is not null && await Task.WhenAny(held, command) == held)
    {
      await held; // Surface the conversion failure while the observer is sampling.
    }

    switch (await command)
    {
      case null:
      case "stop":
        return 0;
      case "render" when scenario == "idle":
        await RenderAsync(converter);
        Console.WriteLine("""{"event":"rendered"}""");
        break;
      default:
        throw new InvalidOperationException($"Unexpected observer command in {scenario}.");
    }
  }
}
finally
{
  if (held is not null)
  {
    await stop.CancelAsync();
    await held;
  }
}

static BrowserInstance ReportCurrentBrowser(BrowserManager browsers)
{
  var browser = browsers.Current ?? throw new InvalidOperationException("No current browser.");
  JsonObject message = new()
  {
    ["event"] = "browser",
    ["pid"] = browser.ProcessId,
    ["profile"] = browser.ProfileDirectory,
    ["endpoint"] = browser.Endpoint.AbsoluteUri,
  };
  Console.WriteLine(message.ToJsonString());
  return browser;
}

static async Task RenderAsync(IHtmlToPdfConverter converter)
{
  using MemoryStream destination = new();
  var result = await converter.ConvertAsync("<p>Host crash control</p>", destination);
  if (result.IsT1)
  {
    throw new InvalidOperationException(result.AsT1.Message, result.AsT1.Exception);
  }

  var pdf = destination.ToArray();
  if (
    !PdfInspector.HasPdfHeader(pdf)
    || !PdfInspector.HasEofMarker(pdf)
    || PdfInspector.CountPages(pdf) != 1
  )
  {
    throw new InvalidDataException("Expected a complete one-page PDF.");
  }
}

static async Task HoldConversionAsync(IHtmlToPdfConverter converter, CancellationToken token)
{
  var result = await converter.ConvertAsync(
    "<p>Waiting for the host to exit</p>",
    Stream.Null,
    new PdfOptions { WaitForSignal = "holdUntilCrash", WaitTimeout = Timeout.InfiniteTimeSpan },
    token
  );
  if (
    !token.IsCancellationRequested
    || !result.IsT1
    || result.AsT1.Kind != ConversionErrorKind.Canceled
  )
  {
    throw new InvalidOperationException($"The held conversion returned early: {result.Value}");
  }
}
