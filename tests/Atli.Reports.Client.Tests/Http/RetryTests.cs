using System.Buffers;
using System.Globalization;
using System.Net;
using System.Text.Encodings.Web;
using System.Text.Json;
using Atli.Reports.Client.Http;
using Atli.Reports.Client.Tests.Support;
using Atli.Reports.Engine;
using Microsoft.Extensions.DependencyInjection;

namespace Atli.Reports.Client.Tests.Http;

/// <summary>
/// What the client retries, and how long it waits first.
/// </summary>
public class RetryTests
{
  private static CancellationToken TestToken => TestContext.Current!.Execution.CancellationToken;

  [Test]
  [Arguments("Busy", 1)]
  // Beyond the exponential back-off, which first waits under 1.4 seconds.
  [Arguments("BrowserUnavailable", 3)]
  public async Task A_busy_server_is_retried_after_exactly_its_retry_after_delay(
    string kind,
    int seconds
  )
  {
    var attempts = 0;
    await using var server = StubServer.Start(
      (_, _) =>
        Task.FromResult(
          Interlocked.Increment(ref attempts) == 1
            ? StubServer.Problem(
              HttpStatusCode.ServiceUnavailable,
              kind,
              retryAfter: seconds.ToString(CultureInfo.InvariantCulture)
            )
            : StubServer.Pdf("%PDF-1.7 %%EOF"u8.ToArray())
        )
    );
    using MemoryStream destination = new();
    var retryAfter = TimeSpan.FromSeconds(seconds);

    var conversion = server
      .Converter.ConvertAsync("<p>x</p>", destination, null, TestToken)
      .AsTask();
    await server.Clock.WaitForTimerAsync(retryAfter, TestToken);
    server.Clock.Advance(retryAfter - TestClock.Tick);
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(1);
    server.Clock.Advance(TestClock.Tick);
    var result = await conversion;

    await Assert.That(result.IsT0).IsTrue();
    await Assert.That(attempts).IsEqualTo(2);
    await Assert.That(destination.ToArray()).IsEquivalentTo("%PDF-1.7 %%EOF"u8.ToArray());
  }

  [Test]
  public async Task A_server_that_stays_busy_ends_as_busy_once_the_retries_are_spent()
  {
    await using var server = StubServer.Answering(
      HttpStatusCode.ServiceUnavailable,
      "Busy",
      retryAfter: "0",
      configure: settings => settings.MaxRetryAttempts = 2
    );

    var result = await server.Converter.ConvertAsync("<p>x</p>", Stream.Null, null, TestToken);

    await Assert.That(result.AsT1.Kind).IsEqualTo(ConversionErrorKind.Busy);
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(3);
  }

  [Test]
  public async Task A_transport_failure_is_retried_after_a_back_off()
  {
    var attempts = 0;
    await using var server = StubServer.Start(
      (_, _) =>
        Interlocked.Increment(ref attempts) == 1
          ? throw new HttpRequestException(HttpRequestError.ConnectionError, "Connection refused")
          : Task.FromResult(StubServer.Pdf("%PDF-1.7 %%EOF"u8.ToArray()))
    );

    var conversion = server
      .Converter.ConvertAsync("<p>x</p>", Stream.Null, null, TestToken)
      .AsTask();
    // The exponential back-off from one second, with jitter, first waits under 1.4 seconds.
    var backOff = await server.Clock.WaitForTimerWithinAsync(TimeSpan.FromSeconds(1.4), TestToken);
    server.Clock.Advance(backOff - TestClock.Tick);
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(1);
    server.Clock.Advance(TestClock.Tick);
    var result = await conversion;

    await Assert.That(result.IsT0).IsTrue();
    await Assert.That(attempts).IsEqualTo(2);
  }

  [Test]
  public async Task The_total_timeout_cuts_the_retries_short()
  {
    await using var server = StubServer.Answering(
      HttpStatusCode.ServiceUnavailable,
      "Busy",
      retryAfter: "10",
      configure: settings =>
      {
        settings.TotalTimeout = TimeSpan.FromSeconds(25);
        settings.MaxRetryAttempts = 5;
      }
    );
    var retryAfter = TimeSpan.FromSeconds(10);

    var conversion = server
      .Converter.ConvertAsync("<p>x</p>", Stream.Null, null, TestToken)
      .AsTask();
    await server.Clock.WaitForTimerAsync(retryAfter, TestToken);
    server.Clock.Advance(retryAfter);
    await server.Clock.WaitForTimerAsync(retryAfter, TestToken);
    server.Clock.Advance(retryAfter);
    // The third attempt, at 20 seconds, would be retried at 30; the total timeout comes at 25.
    await server.Clock.WaitForTimerAsync(retryAfter, TestToken);
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(3);
    server.Clock.Advance(TimeSpan.FromSeconds(5) - TestClock.Tick);
    await Assert.That(conversion.IsCompleted).IsFalse();
    server.Clock.Advance(TestClock.Tick);
    var result = await conversion;

    await Assert.That(result.AsT1.Kind).IsEqualTo(ConversionErrorKind.Timeout);
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(3);
  }

  [Test]
  [Arguments(HttpStatusCode.BadRequest, "InvalidRequest")]
  [Arguments(HttpStatusCode.UnprocessableEntity, "PolicyDenied")]
  [Arguments(HttpStatusCode.UnprocessableEntity, "SignalTimeout")]
  [Arguments(HttpStatusCode.InternalServerError, "RenderFailed")]
  [Arguments(HttpStatusCode.GatewayTimeout, "Timeout")]
  public async Task Answers_another_attempt_cannot_fix_are_not_retried(
    HttpStatusCode status,
    string kind
  )
  {
    await using var server = StubServer.Answering(status, kind);

    var result = await server.Converter.ConvertAsync("<p>x</p>", Stream.Null, null, TestToken);

    await Assert.That(result.IsT1).IsTrue();
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(1);
  }

  [Test]
  [Arguments(true)]
  [Arguments(false)]
  public async Task The_standard_resilience_handler_of_service_defaults_does_not_apply(
    bool defaultsFirst
  )
  {
    // Aspire's service defaults add AddStandardResilienceHandler to every HttpClient. It would retry
    // the 500 and cut attempts off after 10 seconds.
    Action<IServiceCollection> serviceDefaults = services =>
      services.ConfigureHttpClientDefaults(http => http.AddStandardResilienceHandler());
    var attempts = 0;
    await using var server = StubServer.Start(
      (_, _) =>
        Task.FromResult(
          Interlocked.Increment(ref attempts) == 1
            ? StubServer.Problem(HttpStatusCode.ServiceUnavailable, "Busy", retryAfter: "0")
            : StubServer.Problem(HttpStatusCode.InternalServerError, "RenderFailed")
        ),
      servicesBefore: defaultsFirst ? serviceDefaults : null,
      servicesAfter: defaultsFirst ? null : serviceDefaults
    );

    var result = await server.Converter.ConvertAsync("<p>x</p>", Stream.Null, null, TestToken);

    await Assert.That(result.AsT1.Kind).IsEqualTo(ConversionErrorKind.RenderFailed);
    // The client's own retry took the 503; nothing retried the 500.
    await Assert.That(attempts).IsEqualTo(2);
  }

  [Test]
  [Arguments(0, false)]
  [Arguments(4095, false)]
  [Arguments(8191, true)]
  public async Task Each_attempt_sends_the_whole_request_again(int prefixLength, bool malformed)
  {
    // Put the high surrogate at the last UTF-16 unit of a segment in both large cases.
    var prefix = "<p class=\"test\">é & \\\n\t".PadRight(prefixLength, 'x');
    var html = prefix + (malformed ? "\uD800z\uDC00\uD800" : "\U0001F680</p>");
    PdfOptions options = new() { HeaderTemplate = "<b>\"é\" &</b>", Scale = 1.5 };
    var attempts = 0;
    await using var server = StubServer.Start(
      (_, _) =>
        Task.FromResult(
          Interlocked.Increment(ref attempts) == 1
            ? StubServer.Problem(HttpStatusCode.ServiceUnavailable, "Busy", retryAfter: "0")
            : StubServer.Pdf("%PDF-1.7 %%EOF"u8.ToArray())
        )
    );

    var result = await server.Converter.ConvertAsync(html, Stream.Null, options, TestToken);

    ArrayBufferWriter<byte> expected = new();
    using (
      Utf8JsonWriter writer = new(
        expected,
        new() { Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping }
      )
    )
    {
      writer.WriteStartObject();
      writer.WriteString("html", html);
      writer.WritePropertyName("options");
      JsonSerializer.Serialize(
        writer,
        ConvertRequestBody.Create(html, options).Options,
        RequestJson.TypeInfo.Options.GetTypeInfo<PdfOptionsBody>()
      );
      writer.WriteEndObject();
    }

    await Assert.That(result.IsT0).IsTrue();
    await Assert.That(server.Handler.Requests.Count).IsEqualTo(2);
    foreach (var request in server.Handler.Requests)
    {
      await Assert.That(request.BodyBytes.AsSpan().SequenceEqual(expected.WrittenSpan)).IsTrue();
    }
  }
}
