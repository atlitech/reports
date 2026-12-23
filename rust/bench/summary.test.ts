import { describe, expect, test } from "bun:test";
import { BUDGET } from "./results.ts";
import { four, grouped, markdown, text, type Findings } from "./summary.ts";
import { budgetFor, rows, type Metric, type Row, type Values } from "./verdicts.ts";

const budget = budgetFor(BUDGET, () => true);
const ten = (...values: number[]) => ({ ...Array.from({ length: 10 }, (_, index) => values[index % values.length]!) });
const judged = (numbers: { [metric in Metric]?: Record<string, [number[], number[]]> }, by = budget) => rows(
  Object.fromEntries(Object.entries(numbers).map(([metric, cells]) => [metric, Object.fromEntries(Object.entries(cells).map(([cell, [base, candidate]]) => [cell, { base: ten(...base), candidate: ten(...candidate) }]))])) as Values, by,
);
const said = (found: Row[], more: Partial<Findings> = {}) => text({ title: "a against b", rows: found, failures: {}, warnings: [], ...more });

const all = judged({
  cpu_ms: { "short@1": [[100], [120]] },
  pdfs_s: { "short@1": [[10], [12]] },
  p50_ms: { "short@1": [[10, 11], [11, 10]] },
  server_mb: { "short@1": [[10], [12]] },
  server_cpu_ms: { "short@1": [[10], [8]] },
});
/** Everything that users notice is fine. */
const fine = all.filter((row) => row.metric !== "cpu_ms");

describe("the text", () => {
  test("has what users notice first and leads with what got worse", () => {
    const lines = said(all).split("\n");
    expect(lines[0]).toBe("FAIL: for users 1 over budget, 1 worse, 1 better, 1 not distinguished; 1 warning from inside the server");
    const order = ["What users notice", "CPU per PDF", "PDFs per second", "Latency, median", "What explains it", "Server memory", "Server CPU"];
    const found = order.map((part) => lines.findIndex((line) => line.includes(part)));
    expect(found).toEqual(found.toSorted((a, b) => a - b));
    const line = (part: string) => lines.find((one) => one.includes(part));
    expect(line("CPU per PDF")).toMatch(/OVER BUDGET +CPU per PDF +100\.0 +120\.0 ms +\+20\.0% .*allowed 2%/);
    // What could still hide in an undecided number is what its reader wants to know.
    expect(line("Latency, median")).toMatch(/not distinguished +Latency, median .*at most 10\.0% worse/);
    expect(line("Server memory")).toMatch(/OVER, WARNS +Server memory, peak .*allowed 5%/);
  });

  test("warns of a loss inside the server and does not fail", () => {
    expect(said(fine)).toStartWith("OK: for users 0 worse, 1 better, 1 not distinguished; 1 warning");
  });

  test("fails for a number beyond its stop and says so", () => {
    const found = said([...fine, ...judged({ server_mb: { "short@1": [[80], [80]] } })]);
    expect(found).toStartWith("FAIL: 1 beyond the stop; ");
    expect(found).toMatch(/BEYOND STOP +Server memory, peak .*no version may pass 75\.00/);
  });

  test("leads with a single scenario over budget too", () => {
    const found = said(judged({ cpu_ms: { "short@1": [[100], [120]], "long@1": [[120], [100]] } }));
    expect(found).toStartWith("FAIL: for users 1 over budget");
    expect(found).toMatch(/OVER BUDGET +CPU per PDF, short@1/);
    expect(found).toMatch(/In one scenario only.*\n  better +CPU per PDF, long@1/);
  });

  test("gives the reason of an accepted loss", () => {
    const accepted = [{ metric: "cpu_ms", scenario: "scripted", allowed: 0.1, since: "abc", reason: "It waits." }];
    const found = said(judged({ cpu_ms: { "scripted@1": [[100], [108]] } }, { allowed: { cpu_ms: 0.02 }, stop: {}, accepted }));
    expect(found).toStartWith("OK: for users 1 worse");
    expect(found).toMatch(/WORSE +CPU per PDF .*accepted: It waits\./);
  });

  test("puts failures first, and those of the candidate fail", () => {
    const found = said(fine, { failures: { candidate: { runs: 3, reason: "load short@1: http_500" } } });
    expect(found).toStartWith("FAIL: 3 runs FAILED");
    expect(found).toContain("http_500");
    expect(said(fine, { failures: { base: { runs: 1, reason: "gone" } } })).toStartWith("OK: 1 runs FAILED; ");
  });

  test("does not call too much noise OK", () => {
    const found = said(judged({ cpu_ms: { "short@1": [[100, 150], [150, 100]] } }));
    expect(found).toStartWith("UNCLEAR: ");
    expect(found).toContain("could be 50% worse");
    expect(said([])).toStartWith("UNCLEAR: nothing that users notice");
  });
});

test("the Markdown has a table for each group", () => {
  const found = markdown({ title: "a against b", rows: all, failures: {}, warnings: ["Noisy."] });
  expect(found).toStartWith("## FAIL: for users 1 over budget");
  const [users, causes] = found.split("### What users notice")[1]!.split("### What explains it");
  expect(users).toContain("| **OVER BUDGET** | CPU per PDF | 100.0 | 120.0 ms | +20.0% |");
  expect(causes).toContain("| **OVER, WARNS** | Server memory, peak |");
  expect(found).toContain("> Noisy.");
  expect(new Set(found.split("\n").filter((line) => line.startsWith("|")).map((line) => line.split("|").length))).toEqual(new Set([8]));
});

test("numbers keep four digits, and thousands are grouped", () => {
  expect([0, 0.012345, 1.23456, 123.456, 12_345.6].map(four)).toEqual(["0", "0.01235", "1.235", "123.5", "12,346"]);
  expect(grouped(1_234_567.12345, 5)).toBe("1,234,567.12345");
});
