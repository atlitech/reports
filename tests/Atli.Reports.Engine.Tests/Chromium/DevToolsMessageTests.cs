using System.Buffers;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using Atli.Reports.Engine.Chromium.Protocol.Messages;

namespace Atli.Reports.Engine.Tests.Chromium;

public class DevToolsMessageTests
{
  [Test]
  [Arguments("")]
  [Arguments("FB")]
  [Arguments("FBFF")]
  [Arguments("FBFFFF")]
  public async Task Binary_parameters_preserve_the_Base64_wire_encoding(string hex)
  {
    var bytes = Convert.FromHexString(hex);
    DevToolsMessage message = new("Fetch.fulfillRequest");
    message.Parameters.Add("body", bytes);
    ArrayBufferWriter<byte> encoded = new();
    using (Utf8JsonWriter writer = new(encoded))
    {
      message.WriteTo(writer, 1, "session");
    }

    using var document = JsonDocument.Parse(encoded.WrittenMemory);
    var body = document.RootElement.GetProperty("params").GetProperty("body");
    await Assert.That(body.GetRawText()).IsEqualTo($"\"{Convert.ToBase64String(bytes)}\"");
  }

  [Test]
  [Arguments(4095)]
  [Arguments(4096)]
  [Arguments(4097)]
  [Arguments(8192)]
  public async Task Html_preserves_its_JSON_escaping_at_the_segment_threshold(int length)
  {
    const string escaped = "<é\"\\\t\n\u2028";
    var html = escaped + new string('x', length - escaped.Length - 1) + '\\';

    await AssertHtmlEncodingAsync(html);
  }

  [Test]
  public async Task Html_preserves_paired_and_unpaired_surrogates_across_segments()
  {
    // Split a valid pair across the first 4,096-unit boundary, and leave a high surrogate
    // unpaired at the second boundary. Also cover an isolated low surrogate and a final high.
    var html =
      new string('x', 4095)
      + "\U0001F680"
      + new string('y', 4094)
      + '\uD800'
      + 'z'
      + '\uDC00'
      + '\uD800';

    await AssertHtmlEncodingAsync(html);
  }

  private static async Task AssertHtmlEncodingAsync(string html)
  {
    JsonWriterOptions options = new()
    {
      Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
      SkipValidation = true,
    };
    ArrayBufferWriter<byte> expected = new();
    using (Utf8JsonWriter writer = new(expected, options))
    {
      writer.WriteStartObject();
      writer.WriteString("frameId", "target-1");
      writer.WriteString("html", html);
      writer.WriteEndObject();
    }

    DevToolsMessage message = new("Page.setDocumentContent");
    message.Parameters.Add("frameId", "target-1");
    message.Parameters.Add("html", html);
    ArrayBufferWriter<byte> actual = new();
    using (Utf8JsonWriter writer = new(actual, options))
    {
      message.WriteTo(writer, 1, "session");
    }

    using var document = JsonDocument.Parse(actual.WrittenMemory);
    var parameters = document.RootElement.GetProperty("params").GetRawText();
    await Assert.That(parameters).IsEqualTo(Encoding.UTF8.GetString(expected.WrittenSpan));
  }
}
