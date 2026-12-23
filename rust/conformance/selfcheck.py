#!/usr/bin/env python3
"""Checks that the suite can fail: breaks the server under test on purpose, one way at a time.

Each line below is a defect and the tests that must notice it. The defects are put in from outside,
by a proxy that damages the traffic (suite/faults.py) or by a setting that turns a feature off or
changes a limit. A named test that still passes is an error here. So is one that fails behind a proxy
that damages nothing, since its failure would prove nothing.

What the two servers do differently is checked with --other, an image of the other server: passed off
as this one, it must fail every test that expects something else of it.
"""

import argparse
import concurrent.futures
import pathlib
import re
import subprocess
import sys
import time

RUN = pathlib.Path(__file__).with_name("run.py")
LIMITS, ENGINE = "ReportsServer__Limits__", "ReportsEngine__"

# What is broken, the arguments that break it, and tests that must fail.
DEFECTS = [
    ("a 400 becomes a 422", ["--fault", "status"], ["BodyTests.test_blank_html", "SignalTests.test_a_blank_name"]),
    ("another Retry-After", ["--fault", "retry-after"],
     ["QueueTests.test_no_queue", "CallerLimitTests.test_a_callers_own_limit", "MissingBrowserTests.test_an_executable"]),
    ("no Content-Disposition", ["--fault", "disposition"], ["SuccessTests.test_answers_the_pdf"]),
    ("no WWW-Authenticate", ["--fault", "challenge"], ["ApiKeyTests.test_a_missing_key", "JwtTests.test_no_token"]),
    ("no Allow", ["--fault", "allow"], ["RouteTests.test_other_methods_on_convert"]),
    ("problems as plain JSON", ["--fault", "problem-type"], ["RouteTests.test_unknown_paths"]),
    ("a PDF without its last chunk", ["--fault", "truncate"],
     ["SuccessTests.test_answers_the_pdf", "RoutingTests.test_the_pdf_is_relayed"]),
    ("a PDF sent whole", ["--fault", "buffer"], ["SuccessTests.test_streams_with_chunked", "SuccessTests.test_a_large_pdf"]),
    ("another kind", ["--fault", "kind"], ["BodyTests.test_a_body_that_is_not_a_request"]),
    ("a malformed trace ID", ["--fault", "trace"], ["RouteTests.test_unknown_paths"]),
    ("another health status", ["--fault", "health"], ["HealthTests.test_probes", "GatewayHealthTests.test_the_configuration"]),
    *(
        (f"{option} is ignored", ["--rewrite", f'"{option}"=>"{option[:-1]}_"'], [test])
        for option, test in {
            "orientation": "PdfOptionTests.test_orientation", "paperSize": "PdfOptionTests.test_paper_sizes",
            "paperWidth": "PdfOptionTests.test_a_custom_size", "margins": "PdfOptionTests.test_margins",
            "bottom": "PdfOptionTests.test_right_and_bottom", "right": "PdfOptionTests.test_right_and_bottom",
            "printBackground": "PdfOptionTests.test_print_background", "scale": "PdfOptionTests.test_scale",
            "headerTemplate": "PdfOptionTests.test_header_and_footer", "footerTemplate": "PdfOptionTests.test_header_and_footer",
            "displayHeaderFooter": "PdfOptionTests.test_header_and_footer", "pageRanges": "PdfOptionTests.test_page_ranges",
            "preferCSSPageSize": "PdfOptionTests.test_css_page_size", "generateTaggedPdf": "PdfOptionTests.test_tagging",
            "waitForSignal": "SignalTests.test_waits_until", "waitTimeoutSeconds": "SignalTests.test_never_called",
        }.items()
    ),
    ("the network policy is off", ["-e", ENGINE + "Network__Mode=Unrestricted"],
     ["DisabledTests.test_external_resources", "DisabledTests.test_channels", "AllowListTests.test_every_other_origin",
      "NetworkLimitTests.test_the_size_of_one", "PrivateAddressTests.test_private"]),
    ("the policy allows nothing", ["-e", ENGINE + "Network__Mode=Disabled"], ["AllowListTests.test_the_listed_origin"]),
    ("no limit per caller", ["-e", LIMITS + "MaxConcurrentRequestsPerCaller=60"], ["CallerLimitTests.test_the_default_of_four"]),
    ("no limit across callers", ["-e", "ReportsServer__MaxConcurrentRequests=999"], ["CallerLimitTests.test_the_servers_limit"]),
    ("a longer deadline", ["-e", "ReportsServer__Callers__0__Limits__RequestTimeout=00:00:18"],
     ["DeadlineTests.test_a_deadline_before"]),
    ("a queue without end", ["-e", ENGINE + "Concurrency__MaxQueueLength=100"], ["QueueTests.test_a_full_queue", "QueueTests.test_no_queue"]),
    ("no queueing", ["-e", ENGINE + "Concurrency__MaxQueueLength=0"], ["QueueTests.test_turns_come"]),
    ("too many at once", ["-e", ENGINE + "Concurrency__MaxConcurrentConversions=5"],
     ["QueueTests.test_conversions_run_side", "QueueTests.test_turns_come"]),
    ("a larger body limit", ["-e", LIMITS + "MaxRequestBodyBytes=20000000"], ["AdmittedBodyTests.test_ten_mebibytes"]),
    ("no sandbox", ["-e", ENGINE + "Browser__NoSandbox=true"], ["BrowserProcessTests.test_the_sandbox"]),
    ("no drain at shutdown", ["-e", ENGINE + "Browser__ShutdownTimeout=00:00:00", "-e", "HostOptions__ShutdownTimeout=00:00:00.1"],
     ["ShutdownTests.test_a_running_conversion"]),
    ("the engine in place of the gateway", ["-e", "ReportsServer__Mode=Integrated"],
     ["RoutingTests.test_which_tenant", "RoutingTests.test_it_starts_no_browser", "AnswerTests.test_a_pdf_cut_short"]),
    ("records cached for ever", ["-e", "ReportsServer__Gateway__Records__CacheDuration=01:00:00"], ["FileRecordTests.test_records_are_read"]),
    *(
        (f"{old} becomes {new}", ["--rewrite", f"{old}=>{new}"], ["ScriptFreeTests." + test])
        for old, new, test in [
            ("'font-family:f'", "'font-family:g'", "test_text_and_fonts"), ("image/svg+xml", "image/svg-xml", "test_images_and_drawings"),
            ("loading=lazy", "src=x:      ", "test_images_nobody_scrolled_to"),
            ("content-visibility:auto", "display:none;x:12345678", "test_content_that_is_drawn_when_seen"),
            ("1ms forwards", "1ms paused  ", "test_animations"), ("@media print", "@media xrint", "test_style_sheets_for_print"),
            ("@page", "@pagx", "test_page_rules"), ("<thead>", "<tbody>", "test_forms_and_tables"),
            ("<noscript>", "<noscripx>", "test_scripts_count_as_enabled"), ("srcdoc", "srcdox", "test_frames_and_shadows"),
        ]
    ),
    ("unusual page ranges are ignored", ["--rewrite", '"pageRanges"=>"pageRange_"'], ["PdfOptionTests.test_unusual_page_ranges"]),
    ("a scale of 2 becomes 3", ["--rewrite", '"scale": 2=>"scale": 3'], ["PdfOptionTests.test_the_last_values"]),
    ("page ranges are ignored", ["--rewrite", '"pageRanges"=>"pageRange_"'], ["RejectedOptionTests.test_pages_the_document"]),
    ("a window that does not close", ["--rewrite", "window.close=>window.focus"],
     ["DialogTests.test_a_window_that_closes", "BadDocumentTests.test_a_document_that_closes"]),
    ("a print that throws the content away", ["--rewrite", "print()=>stop(1)"], ["DialogTests.test_other_requests"]),
    ("a policy that lets everything out", ["-e", ENGINE + "Network__Mode=Unrestricted"],
     ["DisguisedTests.test_a_script_in_disguise", "DisguisedTests.test_requests_without_a_script",
      "DisguisedTests.test_a_script_that_may"]),
    ("a policy that refuses web sockets", ["-e", ENGINE + "Network__Mode=Disabled"], ["UnrestrictedTests.test_a_web_socket"]),
    ("a name to look up becomes a style sheet", ["--rewrite", "rel=dns-prefetch=>rel=stylesheet  "],
     ["DisguisedTests.test_what_asks_for_nothing"]),
    ("no header", ["--rewrite", '"headerTemplate"=>"headerTemplat_"'], ["DisguisedTests.test_scripts_in_a_header"]),
    ("what is no script is one", ["--rewrite", "text/x=>module"], ["DisguisedTests.test_what_is_no_script"]),
    ("no proxy that refuses requests", ["-e", ENGINE + "Network__Mode=Unrestricted"], ["PortTests.test_the_browser_listens"]),
    ("lazy images that wait for somebody to scroll", ["-e", ENGINE + "Browser__ExtraArguments__0=--blink-settings=lazyLoadEnabled=true"],
     ["SlowLoadingTests.test_what_is_slow"]),
    ("animations that end as they begin", ["--rewrite", "to{visibility:visible}=>to{visibility:hidden }"],
     ["MovingTests.test_what_ends", "MovingTests.test_after_a_signal"]),
    ("no limit per tenant", ["-e", "ReportsServer__Gateway__MaxConcurrentRequestsPerTenant=50"], ["TenantLimitTests.test_the_gateways_limit"]),
]


# What the servers do differently on purpose, by module.
DIFFERENT = {
    "test_admission": [
        "CallerLimitTests.test_whether_a_refusal", "CallerLimitTests.test_refused_requests", "DeadlineTests.test_a_steady_upload",
        "QueueTests.test_a_caller_with_many", "ConversionTimeoutTests.test_the_command_timeout",
    ],
    "test_convert": ["SlowLoadingTests.test_what_is_slow", "SlowLoadingTests.test_what_never", "LargePdfTests.test_a_pdf_larger"],
    "test_health": [
        "HealthTests.test_whether_signals", "BadDocumentTests.test_a_document_that_closes",
        "BadDocumentTests.test_a_page_that_crashes", "BadDocumentTests.test_a_script_without_end",
        "BadDocumentTests.test_a_signal_that_never", "BadDocumentTests.test_impossible_options", "BadDocumentTests.test_pages_that",
    ],
    "test_neighbours": ["DialogTests.test_a_dialog"],
    "test_network": ["AllowListTests.test_what_takes_longer"],
    "test_options": [
        "PdfOptionTests.test_enormous_paper", "RejectedOptionTests.test_values_out", "RejectedOptionTests.test_numbers_that_are_not",
    ],
    "test_routes": ["AcceptTests.test_errors_outside", "AcceptTests.test_errors_of_the_endpoint"],
    "test_signal": ["SignalTests.test_a_long_name"],
    "test_static": ["ScriptFreeTests.test_animations"],
    "test_validation": ["ContentTypeTests.test_unknown_and_quoted"],
}
# What only one of them has.
OWN = {
    "rust": {
        "test_convert": ["LargePdfTests.test_in_a_full", "LoadEventTests.test_a_load_event"], "test_health": ["FrozenBrowserTests", "BrowserChecksTests", "LeftoverProfileTests"],
        "test_moving": ["MovingTests.test_what_ends", "MovingTests.test_a_page_that_breaks", "MovingTests.test_after_a_signal"],
        "test_neighbours": ["LargeMessageTests", "MemoryTests.test_a_memory_bomb", "MemoryTests.test_a_document_that_fills", "PortTests.test_with_the_pipe"],
        "test_network": ["DisabledTests.test_a_peer_connection", "AllowListTests.test_an_asset"], "test_signal": ["LongestWaitTests"],
        "test_startup": ["ServerSettingsTests.test_settings_of_the_rust_engine"],
        "test_rollout": ["DrainTests", "ConnectionAgeTests"], "test_security": ["SilentIssuerTests"],
    },
    "dotnet": {"test_health": ["HealthTests.test_failed_conversions_make", "HealthTests.test_failures_of_the_browser"]},
}


def impostors(server):
    """The other server in this one's place: each test that knows them apart must notice."""
    return [
        (f"the other server, in {module}", ["--other"], tests)
        for expectations in (DIFFERENT, OWN[server]) for module, tests in expectations.items()
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--image", required=True, help="a Docker image of a server that passes the suite")
    parser.add_argument("--server", choices=["rust", "dotnet"], default="rust", help="which server it is (rust)")
    parser.add_argument("--other", metavar="IMAGE", help="an image of the other server, to pass off as this one")
    parser.add_argument("-k", default="", help="only defects whose description contains this")
    parser.add_argument("-j", "--workers", type=int, default=4)
    arguments = parser.parse_args()
    run = [sys.executable, RUN, "--server", arguments.server, "--image"]
    listed = subprocess.run([*run, arguments.image, "--list"], capture_output=True, text=True, check=True).stdout.split()
    selected = [defect for defect in DEFECTS if arguments.k in defect[0]]
    if arguments.other:
        selected += [defect for defect in impostors(arguments.server) if arguments.k in defect[0]]

    def check(defect):
        _, options, tests = defect
        image = arguments.image
        if options == ["--other"]:
            options, image = [], arguments.other
        wanted = sorted({identifier for test in tests for identifier in listed if test in identifier})
        assert len(wanted) >= len(set(tests)), f"{tests} name {wanted}"
        patterns = [part for test in wanted for part in ("-k", test)]
        result = subprocess.run(
            [*run, image, "-j", "2", *patterns, *options],
            capture_output=True, text=True, timeout=300,
        )
        failed = re.findall(r"^FAIL (\S+)", result.stdout, re.M)
        # A server that never starts would fail every test; that proves nothing.
        broken = "setUpClass" in result.stdout or "never answered 200" in result.stdout or not result.stdout
        return [test for test in wanted if test not in failed], broken, result

    started, unnoticed = time.monotonic(), 0
    proxied = sorted({test for _, options, tests in selected if "--fault" in options for test in tests})
    if proxied:
        passed, broken, result = check(("nothing", ["--fault", "none"], proxied))
        if broken or result.returncode:
            print("the proxy alone makes tests fail:\n" + result.stdout[-3000:])
            return 1
        print(f"no defect: {len(passed)} tests pass behind the proxy", flush=True)
    with concurrent.futures.ThreadPoolExecutor(arguments.workers) as pool:
        for defect, (missed, broken, result) in zip(selected, pool.map(check, selected)):
            unnoticed += bool(missed or broken)
            verdict = "NOT NOTICED by " + ", ".join(missed) if missed else "INCONCLUSIVE" if broken else "noticed"
            print(f"{defect[0]}: {verdict}", flush=True)
            if missed or broken:
                print(result.stdout[-1500:] + result.stderr[-1500:])
    print(f"\n{len(selected)} defects, {len(selected) - unnoticed} noticed, {time.monotonic() - started:.1f} s")
    return 1 if unnoticed else 0


if __name__ == "__main__":
    sys.exit(main())
