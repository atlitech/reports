using System.Text.Json;

namespace Atli.Reports.Serialization;

internal static class HtmlJsonWriter
{
  internal const int SegmentLength = 4096;

  // Limit the JSON writer's temporary escaping buffer while emitting one string value.
  internal static void WriteSegmentedValue(Utf8JsonWriter writer, ReadOnlySpan<char> html)
  {
    while (html.Length > SegmentLength)
    {
      writer.WriteStringValueSegment(html[..SegmentLength], isFinalSegment: false);
      html = html[SegmentLength..];
    }

    writer.WriteStringValueSegment(html, isFinalSegment: true);
  }
}
