using System.Diagnostics;
using System.Globalization;
using Microsoft.Extensions.DependencyInjection;

namespace Atli.Reports.Engine.Tests.Support;

/// <summary>
/// Builds engines that run the Chrome (or Chromium) installed on the machine.
/// </summary>
/// <remarks>
/// The browser runs without its sandbox: Ubuntu 24.04 runners block the user namespaces the sandbox
/// needs, and the HTML here is trusted. Timeouts are generous because a two-core CI runner can be slow
/// to start a browser.
/// </remarks>
internal static class TestEngine
{
  public static readonly TimeSpan GenerousTimeout = TimeSpan.FromSeconds(30);

  public static ServiceProvider Create(
    Action<ReportsEngineOptions>? configure = null,
    Action<IServiceCollection>? configureServices = null
  )
  {
    ServiceCollection services = new();
    services.AddReportsEngine(options =>
    {
      ConfigureForTests(options);
      configure?.Invoke(options);
    });
    configureServices?.Invoke(services);
    return services.BuildServiceProvider();
  }

  public static void ConfigureForTests(ReportsEngineOptions options)
  {
    options.Browser.NoSandbox = true;
    options.Browser.DisableDevShmUsage = true;
    options.Browser.StartupTimeout = TimeSpan.FromSeconds(60);
    options.Browser.CommandTimeout = GenerousTimeout;
  }

  public static async Task<byte[]> ConvertToBytesAsync(
    this IHtmlToPdfConverter converter,
    string html,
    PdfOptions? options = null
  )
  {
    var result = await converter.ConvertAsync(
      html,
      options,
      TestContext.Current!.Execution.CancellationToken
    );
    if (result.TryPickT1(out var error, out var pdf))
    {
      throw new InvalidOperationException($"The conversion failed: {Describe(error)}");
    }

    await using (pdf)
    {
      using MemoryStream copy = new();
      await pdf.CopyToAsync(copy);
      return copy.ToArray();
    }
  }

  public static string Describe(object value) =>
    value is ConversionError error
      ? $"{error.Kind}: {error.Message} {error.Exception}"
      : "succeeded";

  /// <summary>
  /// The ids of running processes whose command line mentions <paramref name="text"/>, for example a
  /// profile directory.
  /// </summary>
  public static async Task<IReadOnlyList<int>> FindProcessesAsync(string text)
  {
    if (OperatingSystem.IsWindows())
    {
      return await FindWindowsProcessesAsync(text);
    }

    ProcessStartInfo startInfo = new("ps", "-axo pid=,command=")
    {
      RedirectStandardOutput = true,
      UseShellExecute = false,
    };
    using var ps = Process.Start(startInfo)!;
    var output = await ps.StandardOutput.ReadToEndAsync();
    await ps.WaitForExitAsync();

    List<int> ids = [];
    foreach (var line in output.Split('\n', StringSplitOptions.RemoveEmptyEntries))
    {
      var trimmed = line.TrimStart();
      var space = trimmed.IndexOf(' ', StringComparison.Ordinal);
      if (
        space > 0
        && trimmed[space..].Contains(text, StringComparison.Ordinal)
        && !trimmed[space..].Contains("ps -axo", StringComparison.Ordinal)
      )
      {
        ids.Add(int.Parse(trimmed[..space], CultureInfo.InvariantCulture));
      }
    }

    return ids;
  }

  private static async Task<IReadOnlyList<int>> FindWindowsProcessesAsync(string text)
  {
    ProcessStartInfo startInfo = new("powershell.exe")
    {
      UseShellExecute = false,
      RedirectStandardOutput = true,
      RedirectStandardError = true,
    };
    // Keep the literal search text out of the query's own command line.
    startInfo.Environment["ATLI_TEST_PROCESS_TEXT"] = text;
    startInfo.ArgumentList.Add("-NoProfile");
    startInfo.ArgumentList.Add("-NonInteractive");
    startInfo.ArgumentList.Add("-Command");
    startInfo.ArgumentList.Add(
      """
      $ErrorActionPreference = 'Stop'
      Get-CimInstance Win32_Process -Property ProcessId,CommandLine |
        Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf($env:ATLI_TEST_PROCESS_TEXT, [StringComparison]::OrdinalIgnoreCase) -ge 0 } |
        Select-Object -ExpandProperty ProcessId
      """
    );
    using var query = Process.Start(startInfo)!;
    var readOutput = query.StandardOutput.ReadToEndAsync();
    var error = await query.StandardError.ReadToEndAsync();
    var output = await readOutput;
    await query.WaitForExitAsync();
    if (query.ExitCode != 0)
    {
      throw new InvalidOperationException(
        $"Windows process query failed ({query.ExitCode}): {error}"
      );
    }

    return output
      .Split('\n', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)
      .Select(line => int.Parse(line, CultureInfo.InvariantCulture))
      .ToList();
  }

  /// <summary>
  /// Waits until <paramref name="condition"/> holds, for at most <paramref name="timeout"/>.
  /// </summary>
  public static async Task<bool> EventuallyAsync(Func<Task<bool>> condition, TimeSpan timeout)
  {
    var stopwatch = Stopwatch.StartNew();
    while (true)
    {
      if (await condition())
      {
        return true;
      }

      if (stopwatch.Elapsed > timeout)
      {
        return false;
      }

      await Task.Delay(50);
    }
  }
}
