#!/usr/bin/env python3
"""Runs the conformance suite against one server. See README.md."""

import argparse
import concurrent.futures
import fnmatch
import os
import pathlib
import signal
import sys
import threading
import time
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
sys.dont_write_bytecode = True

from suite import faults, server  # noqa: E402


class Result(unittest.TestResult):
    def __init__(self):
        super().__init__()
        self.passed = 0
        self.problems = []  # (test id, note, traceback)
        self.times = []  # (seconds, test id)

    def startTest(self, test):
        super().startTest(test)
        self._begun = time.monotonic()

    def stopTest(self, test):
        self.times.append((time.monotonic() - self._begun, test.id()))

    def addSuccess(self, test):
        self.passed += 1

    def _problem(self, test, error):
        method = getattr(test, getattr(test, "_testMethodName", ""), None)
        note = getattr(method, "deviation", None)
        self.problems.append((test.id(), note, self._exc_info_to_string(error, test)))

    def addError(self, test, error):
        self._problem(test, error)

    addFailure = addError

    def addSubTest(self, test, subtest, error):
        if error is not None:
            method = getattr(test, test._testMethodName)
            self.problems.append((
                subtest.id(), getattr(method, "deviation", None), self._exc_info_to_string(error, test)
            ))


def matches(identifier, patterns):
    return not patterns or any(
        fnmatch.fnmatchcase(identifier, p) if "*" in p else p.lower() in identifier.lower()
        for p in patterns
    )


def load(patterns):
    """The selected tests, by class, and how many of them are only for the other server."""
    classes, elsewhere = {}, 0

    def walk(item):
        nonlocal elsewhere
        if isinstance(item, unittest.TestSuite):
            for child in item:
                walk(child)
        elif isinstance(item, unittest.loader._FailedTest):
            raise SystemExit(f"cannot load the tests: {item._exception}")
        elif matches(item.id(), patterns):
            wanted = getattr(getattr(item, item._testMethodName), "only", getattr(item, "only", None))
            if wanted in (None, server.Target.server):
                classes.setdefault(type(item), []).append(item)
            else:
                elsewhere += 1

    here = pathlib.Path(__file__).resolve().parent
    walk(unittest.TestLoader().discover(str(here / "suite"), "test_*.py", str(here)))
    return classes, elsewhere


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--image", help="a Docker image of the server")
    target.add_argument("--command", help="the command line of a local server binary")
    parser.add_argument("--server", choices=["rust", "dotnet"], default="rust",
                        help="which server it is, and so what to expect where the two differ (rust)")
    parser.add_argument("-k", action="append", default=[], metavar="PATTERN",
                        help="only tests whose ID contains PATTERN (or matches it, with *); repeatable")
    parser.add_argument("-j", "--workers", type=int, default=6, help="test classes to run at once (6)")
    parser.add_argument("-e", "--env", action="append", default=[], metavar="NAME=VALUE",
                        help="a setting forced onto every server; repeatable")
    parser.add_argument("--fault", choices=sorted(faults.FAULTS),
                        help="damage the responses on purpose, to check that the suite notices")
    parser.add_argument("--rewrite", metavar="OLD=>NEW", help="the same for the requests: replace a text in them")
    parser.add_argument("--record", action="store_true", help="rewrite the golden OpenAPI documents; needs --server dotnet")
    parser.add_argument("-l", "--list", action="store_true", help="list the selected tests")
    parser.add_argument("-v", "--verbose", action="store_true", help="show durations")
    arguments = parser.parse_args()

    if arguments.record and arguments.server != "dotnet":
        parser.error("--record needs --server dotnet, whose documents are the golden ones")
    server.Target.server = arguments.server
    server.Target.image = arguments.image
    server.Target.command = arguments.command
    server.Target.extra_env = dict(pair.split("=", 1) for pair in arguments.env)
    server.Target.record = arguments.record
    if arguments.fault or arguments.rewrite:
        server.Target.fault = faults.injector(arguments.fault, arguments.rewrite)

    classes, elsewhere = load(arguments.k)
    total = sum(map(len, classes.values()))
    if arguments.list:
        for tests in classes.values():
            print(*(test.id() for test in tests), sep="\n")
        return 0
    if not total:
        print("no test matches", file=sys.stderr)
        return 2

    # Interrupts end the run through the same cleanup as a normal exit.
    def interrupt(*_):
        raise KeyboardInterrupt

    # Both explicitly: a shell starts background commands with SIGINT ignored.
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGINT, interrupt)
    started, lock, results = time.monotonic(), threading.Lock(), []

    def run(case):
        result, begun = Result(), time.monotonic()
        unittest.TestSuite(classes[case]).run(result)
        with lock:
            results.append(result)
            if arguments.verbose or result.problems:
                state = f"{len(result.problems)} FAILED" if result.problems else "ok"
                print(f"{case.__module__.split('.')[-1]}.{case.__name__}: {len(classes[case])} tests, "
                      f"{time.monotonic() - begun:.1f} s, {state}", flush=True)

    pool = concurrent.futures.ThreadPoolExecutor(arguments.workers)
    try:
        ordered = sorted(classes, key=lambda case: -case.cost)
        for future in [pool.submit(run, case) for case in ordered]:
            future.result()
    except KeyboardInterrupt:
        pool.shutdown(wait=False, cancel_futures=True)
        server.clean_up()
        print("interrupted", file=sys.stderr)
        os._exit(130)
    finally:
        server.clean_up()

    problems = [problem for result in results for problem in result.problems]
    skipped = [entry for result in results for entry in result.skipped]
    for identifier, note, traceback in problems:
        label = f" [the documentation says otherwise: NOTES.md, {note}]" if note else ""
        print(f"\nFAIL {identifier}{label}\n{traceback.rstrip()}")
    for test, reason in skipped:
        print(f"skipped {test.id()}: {reason}")
    if arguments.verbose:
        print("\nslowest tests:")
        for seconds, identifier in sorted((t for r in results for t in r.times), reverse=True)[:12]:
            print(f"  {seconds:5.1f} s  {identifier}")
    print(f"\n{total} tests, {sum(r.passed for r in results)} passed, {len(problems)} failures, "
          f"{len(skipped)} skipped, {time.monotonic() - started:.1f} s"
          + (f" (and {elsewhere} only for the other server)" if elsewhere else ""))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
