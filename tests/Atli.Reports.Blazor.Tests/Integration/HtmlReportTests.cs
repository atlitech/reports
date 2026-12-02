using System.Net;
using System.Net.Http.Json;
using System.Text;
using Atli.Reports.Blazor.Extensions;
using Atli.Reports.Blazor.Models;
using Atli.Reports.Blazor.Services;
using Atli.Reports.Blazor.Tests.Reports;
using Atli.Reports.Blazor.Tests.Support;
using Atli.Reports.Engine;
using Microsoft.Extensions.DependencyInjection;

namespace Atli.Reports.Blazor.Tests.Integration;

/// <summary>
/// HTML reports never reach the engine, so they work on machines without a browser. Every test here
/// points the engine at a browser that does not exist to prove it.
/// </summary>
public class HtmlReportTests
{
  private static readonly FileInfo MissingBrowser = new(
    Path.Combine(Path.GetTempPath(), "atli-reports-tests", "no-such-browser")
  );

  [Test]
  public async Task Renders_an_html_report_without_a_browser()
  {
    await using var services = TestEngine.CreateServices(configureServices: UseMissingBrowser);
    var report = services
      .GetRequiredService<BlazorReportRegistry>()
      .AddReport<GreetingReport>(options => options.OutputFormat = ReportOutputFormat.Html);
    using MemoryStream destination = new();

    var result = await services
      .GetRequiredService<IReportService>()
      .GenerateReport(
        destination,
        report,
        new GreetingData("HTML"),
        TestContext.Current!.Execution.CancellationToken
      );

    var html = Encoding.UTF8.GetString(destination.ToArray());
    await Assert.That(result.IsT0).IsTrue();
    await Assert.That(html).StartsWith("<!DOCTYPE html>");
    await Assert.That(html).Contains("<h1>Hello, HTML</h1>");
  }

  [Test]
  public async Task Large_html_exports_match_whole_string_UTF8_on_a_slow_destination()
  {
    var converter = FakeHtmlToPdfConverter.Succeeding();
    await using var services = TestEngine.CreateServices(configureServices: collection =>
      collection.AddSingleton<IHtmlToPdfConverter>(converter)
    );
    var report = services.GetRequiredService<BlazorReportRegistry>().AddReport<StaticReport>();
    report.BaseStyles = string.Concat(Enumerable.Repeat("é\U0001F680\uD800x\uDC00", 10000));
    var service = services.GetRequiredService<IReportService>();
    var token = TestContext.Current!.Execution.CancellationToken;
    await service.GenerateReport(Stream.Null, report, token);
    var expected = Encoding.UTF8.GetBytes(converter.LastHtml!);

    report.OutputFormat = ReportOutputFormat.Html;
    using HtmlDestination destination = new();
    var result = await service.GenerateReport(destination, report, token);

    await Assert.That(result.IsT0).IsTrue();
    await Assert.That(destination.ToArray().AsSpan().SequenceEqual(expected)).IsTrue();
    await Assert.That(destination.Writes).IsGreaterThan(1);
    await Assert.That(destination.LargestWrite).IsLessThanOrEqualTo(16 * 1024);
    await Assert.That(destination.CanWrite).IsTrue();
  }

  [Test]
  [Arguments(true)]
  [Arguments(false)]
  public async Task An_interrupted_html_export_preserves_the_written_prefix(bool cancel)
  {
    await using var services = TestEngine.CreateServices(configureServices: UseMissingBrowser);
    var report = services
      .GetRequiredService<BlazorReportRegistry>()
      .AddReport<StaticReport>(options => options.OutputFormat = ReportOutputFormat.Html);
    report.BaseStyles = new string('x', 65536);
    var service = services.GetRequiredService<IReportService>();
    using var source = CancellationTokenSource.CreateLinkedTokenSource(
      TestContext.Current!.Execution.CancellationToken
    );
    using HtmlDestination destination = new(writes =>
    {
      if (cancel && writes == 1)
      {
        source.Cancel();
      }
      else if (!cancel && writes == 2)
      {
        throw new IOException("Destination failed.");
      }
    });

    if (cancel)
    {
      var result = await service.GenerateReport(destination, report, source.Token);
      await Assert.That(result.AsT1.Kind).IsEqualTo(ConversionErrorKind.Canceled);
    }
    else
    {
      await Assert
        .That(() => service.GenerateReport(destination, report, source.Token).AsTask())
        .Throws<IOException>();
    }

    await Assert.That(destination.Length).IsEqualTo(16 * 1024L);
    await Assert.That(destination.CanWrite).IsTrue();
  }

  [Test]
  public async Task The_mapped_endpoint_returns_the_html()
  {
    await using var server = await TestReportServer.StartAsync(
      app =>
        app.MapBlazorReport<GreetingReport, GreetingData>(options =>
          options.OutputFormat = ReportOutputFormat.Html
        ),
      configureServices: UseMissingBrowser
    );

    using var response = await server.Client.PostAsJsonAsync(
      "/greetingreport",
      new GreetingData("endpoint"),
      TestContext.Current!.Execution.CancellationToken
    );

    await Assert.That(response.StatusCode).IsEqualTo(HttpStatusCode.OK);
    await Assert.That(response.Content.Headers.ContentType?.MediaType).IsEqualTo("text/html");
    await Assert
      .That(response.Content.Headers.ContentDisposition?.FileName)
      .IsEqualTo("GreetingReport.html");
    await Assert.That(await response.Content.ReadAsStringAsync()).Contains("Hello, endpoint");
  }

  [Test]
  public async Task A_pdf_report_without_a_browser_is_503_BrowserUnavailable()
  {
    await using var server = await TestReportServer.StartAsync(
      app => app.MapBlazorReport<StaticReport>(),
      configureServices: UseMissingBrowser
    );

    using var response = await server.Client.PostAsync(
      "/staticreport",
      content: null,
      TestContext.Current!.Execution.CancellationToken
    );

    await Assert.That(response.StatusCode).IsEqualTo(HttpStatusCode.ServiceUnavailable);
    await Assert
      .That(response.Content.Headers.ContentType?.MediaType)
      .IsEqualTo("application/problem+json");
    await Assert.That(response.Content.Headers.ContentDisposition).IsNull();
  }

  private static void UseMissingBrowser(IServiceCollection services) =>
    services.AddReportsEngine(options => options.Browser.ExecutablePath = MissingBrowser.FullName);

  private sealed class HtmlDestination(Action<int>? onWrite = null) : MemoryStream
  {
    public int Writes { get; private set; }
    public int LargestWrite { get; private set; }

    public override async ValueTask WriteAsync(
      ReadOnlyMemory<byte> buffer,
      CancellationToken cancellationToken = default
    )
    {
      await Task.Yield();
      cancellationToken.ThrowIfCancellationRequested();
      LargestWrite = Math.Max(LargestWrite, buffer.Length);
      Writes++;
      onWrite?.Invoke(Writes);
      Write(buffer.Span);
    }

    public override void Flush() => throw new InvalidOperationException("Caller owns flushing.");

    public override Task FlushAsync(CancellationToken cancellationToken) =>
      throw new InvalidOperationException("Caller owns flushing.");
  }
}
