# Chromium host-crash harness

Use this harness to measure what happens to the Engine's browser when its .NET host dies. Each run starts two independent hosts. Both produce a PDF before the observer kills one of them. The other host must render another PDF and shut down gracefully.

| Scenario | State at the instant the observer kills the host |
| --- | --- |
| Idle | The browser finished rendering and is available for another conversion. |
| Active | A conversion has loaded its content and is waiting for a readiness signal. |
| Recycling | The old browser still has the waiting conversion. Its replacement has rendered a PDF. |

### Run on a developer machine

From the repository root, publish the fixture and install the observer's dependency in a Python virtual environment. This example uses Google Chrome on macOS.

```sh
dotnet publish tests/ChromiumHostCrash/Host/Host.csproj -c Release -o artifacts/crash-host
python3 -m venv artifacts/crash-venv
artifacts/crash-venv/bin/python -m pip install -r tests/ChromiumHostCrash/requirements.txt
artifacts/crash-venv/bin/python tests/ChromiumHostCrash/observer.py \
  --host "$PWD/artifacts/crash-host/ChromiumCrashHost" \
  --browser '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' \
  --output "$PWD/artifacts/mac-chrome.json"
```

On Windows, use the virtual environment's `Scripts/python.exe`, `ChromiumCrashHost.exe` and the installed Chrome or Edge executable. Add `--windows-job` to put the host in a job before it starts Chromium.

With Docker running on Linux AMD64 or ARM64, or on an ARM64 Mac, use the container runner to exercise the release image and its sandbox.

```sh
tests/ChromiumHostCrash/run-container.sh artifacts/crash-linux
```

The Linux cases cover the release image's headless shell, full Chrome, and a shell wrapper that stays alive while Chrome runs. The independent observer runs in the same PID namespace as the hosts. The container stays up during observation and cleanup.

### Read the result

Each scenario records a `before` snapshot and `after` samples at approximately zero, two and ten seconds after host termination. Match both `pid` and `started` across snapshots. A change in `ppid` shows reparenting. A zombie has already exited, and `unknown` means the observer could not determine process status. Short-lived descendants can start and exit between samples. Windows reports include job membership where the OS permits the query.

Each browser record shows whether its own DevTools endpoint answered and whether its profile directory still existed. Recycling has two endpoints and two profiles. Check `controlRendered` and `controlStopped` for the second host.

The default characterization records survivors and persistent profiles. A failed fixture startup, failure of the second host to render or shut down, or an observer cleanup error makes the run fail. Add `--require-browser-exit` to also fail on a live process, unknown process status or reachable DevTools endpoint at the ten-second sample. Windows CI enables this check for Chrome and Edge. It records persistent crash profiles separately. [Platform decision and native trials](../../docs/dotnet-11-engineering-plan.md#chromium-cleanup-after-a-host-crash)
