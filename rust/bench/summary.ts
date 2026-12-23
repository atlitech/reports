/** How compare.ts says what it found, as text and as Markdown. No I/O. */

import { CONFIDENCE, METRIC_NAMES, METRICS, SIDES, sum, type Row, type Side, type Verdict } from "./verdicts.ts";

const NOTE = "Not distinguished is not proof of no change: the interval says how large one could be.";
/** When a loss this large could hide, the comparison says too little. */
const NOISY = 0.1;

/** What a summary is made of. */
export type Findings = {
  title: string;
  rows: Row[];
  /** Failed runs, and the last reason. */
  failures: Partial<Record<Side, { runs: number; reason: string }>>;
  warnings: string[];
};

/** With commas between the thousands. */
export const grouped = (value: number, digits: number) => value.toFixed(digits).replace(/\B(?=(\d{3})+(?!\d))(?<!\.\d*)/g, ",");
/** Four significant digits, so that a change of 1% shows. */
export const four = (value: number) => (value ? grouped(value, Math.max(0, 3 - Math.floor(Math.log10(Math.abs(value))))) : "0");
export const percent = (value: number, digits = 1) => `${(value * 100).toFixed(digits)}%`;
export const signed = (value: number) => `${value < 0 ? "" : "+"}${percent(value)}`;

const measured = (row: Row) => METRICS[row.metric].exact === undefined;
const decides = (row: Row) => METRICS[row.metric].decides === true;
const differs = (row: Row) => row.verdict === "worse" || row.verdict === "better";
const name = (row: Row) => METRICS[row.metric].title + (row.cell ? `, ${row.cell}` : "");
/** How much worse the candidate could still be, as a fraction. */
const atMost = (row: Row) => Math.max(0, METRICS[row.metric].better === "higher" ? -row.low : row.high);

/** The interval of a measurement. Counts and sizes have none. */
function span(row: Row): string {
  if (!measured(row)) return "";
  return Number.isFinite(row.low) ? `${signed(row.low)} to ${signed(row.high)}` : row.verdict;
}

function label(row: Row): string {
  if (row.stopped) return "BEYOND STOP";
  if (row.over) return decides(row) ? "OVER BUDGET" : "OVER, WARNS";
  return differs(row) ? row.verdict.toUpperCase() : row.verdict;
}

/** Why a number is where it is in the list, when that is not clear from it. */
function note(row: Row): string {
  if (row.stopped) return `no version may pass ${four(row.stop)}`;
  if (row.over) return `allowed ${percent(row.allowed, 0)}`;
  if (row.verdict === "not distinguished" && measured(row)) return `at most ${percent(atMost(row))} worse`;
  return row.verdict === "worse" && row.accepted ? `accepted: ${row.accepted}` : "";
}

const about = (row: Row, separator: string) => [span(row), note(row)].filter(Boolean).join(separator);

/** What the comparison was too noisy to say, for the numbers that a whole machine's noise shows in. */
function noise(rows: Row[]): string[] {
  return rows
    .filter((row) => !row.cell && ["cpu_ms", "pdfs_s"].includes(row.metric) && row.verdict === "not distinguished" && atMost(row) > NOISY)
    .map((row) => `Too noisy: ${METRICS[row.metric].title} could be ${percent(atMost(row), 0)} worse. Use a quieter machine or more --blocks.`);
}

const VERDICTS: Verdict[] = ["worse", "better", "not distinguished", "too few blocks"];

/** The rows of a group to lead with, worst first, and the scenarios that differ from all of them together. */
function split(rows: Row[]): { lead: Row[]; odd: Row[] } {
  const whole = new Map(rows.filter((row) => !row.cell).map((row) => [row.metric, row]));
  const alone = rows.filter((row) => row.cell);
  // One scenario over budget matters even if the others make up for it.
  const leads = (row: Row) => row.stopped || (row.over && !whole.get(row.metric)?.over);
  const rank = (row: Row) => [Number(!row.fails), Number(!row.over), VERDICTS.indexOf(row.verdict), METRIC_NAMES.indexOf(row.metric), -Math.abs(row.change)];
  return {
    lead: [...whole.values(), ...alone.filter(leads)]
      .map((row) => ({ row, rank: rank(row) }))
      .sort((a, b) => a.rank.map((value, index) => value - b.rank[index]!).find(Boolean) ?? 0)
      .map(({ row }) => row),
    odd: alone.filter((row) => !leads(row) && differs(row) && whole.get(row.metric)?.verdict !== row.verdict),
  };
}

const groups = (rows: Row[]) => [
  { heading: "What users notice, which decides:", ...split(rows.filter(decides)) },
  { heading: "What explains it, which only warns:", ...split(rows.filter((row) => !decides(row))) },
];

/** Counts and sizes have none. */
const luck = (rows: Row[]) => (rows.some(measured) ? " (one in 200 is luck)" : "");

function headline({ rows, failures }: Findings): string {
  const [users, causes] = groups(rows).map(({ lead }) => lead) as [Row[], Row[]];
  const failed = sum(SIDES.map((side) => failures[side]?.runs ?? 0));
  const stopped = [...users, ...causes].filter((row) => row.stopped).length;
  const over = users.filter((row) => row.over).length, warned = causes.filter((row) => row.over).length;
  const counts = VERDICTS.map((verdict, index) => ({ verdict, count: users.filter((row) => row.verdict === verdict).length, always: index < 2 }));
  const parts = [
    failed && `${failed} runs FAILED`,
    stopped && `${stopped} beyond the stop`,
    users.length
      ? `for users ${[over && `${over} over budget`, ...counts.map(({ verdict, count, always }) => (count || always) && `${count} ${verdict}`)].filter(Boolean).join(", ")}`
      : "nothing that users notice was measured",
    warned && `${warned} warning${warned > 1 ? "s" : ""} from inside the server`,
  ];
  const fails = failures.candidate || [...users, ...causes].some((row) => row.fails);
  const unclear = !users.length || noise(users).length || users.some((row) => row.verdict === "too few blocks");
  return `${fails ? "FAIL" : unclear ? "UNCLEAR" : "OK"}: ${parts.filter(Boolean).join("; ")}`;
}

function remarks({ rows, failures, warnings }: Findings): string[] {
  const failed = (["candidate", "base"] as const).flatMap((side) => (failures[side] ? [`${failures[side].runs} runs of the ${side} failed: ${failures[side].reason}`] : []));
  return [...failed, ...warnings, ...noise(rows)];
}

export function text(findings: Findings): string {
  const lines = [headline(findings), findings.title, ...remarks(findings)];
  for (const { heading, lead, odd } of groups(findings.rows)) {
    if (!lead.length) continue;
    lines.push("", `${heading.padEnd(62)}${"before".padStart(9)} ${"now".padStart(9)}     ${"change".padStart(8)}   ${percent(CONFIDENCE)} interval`);
    for (const row of lead) {
      const numbers = `${four(row.base).padStart(9)} ${four(row.candidate).padStart(9)} ${METRICS[row.metric].unit.padEnd(3)}`;
      lines.push(`  ${label(row).padEnd(18)}${name(row).padEnd(42)}${numbers} ${signed(row.change).padStart(8)}   ${about(row, "   ")}`.trimEnd());
    }
    if (odd.length) lines.push(`  In one scenario only${luck(odd)}:`);
    for (const row of odd) lines.push(`  ${row.verdict.padEnd(18)}${name(row).padEnd(66)}${signed(row.change).padStart(8)}   ${about(row, "   ")}`.trimEnd());
  }
  return [...lines, "", NOTE].join("\n");
}

function table(rows: Row[]): string[] {
  return [
    `| | | Before | Now | Change | ${percent(CONFIDENCE)} interval |`,
    "| --- | --- | ---: | ---: | ---: | --- |",
    ...rows.map((row) => {
      const strong = row.over || row.stopped || row.verdict === "worse" ? "**" : "";
      return `| ${strong}${label(row)}${strong} | ${name(row)} | ${four(row.base)} | ${four(row.candidate)} ${METRICS[row.metric].unit} | ${signed(row.change)} | ${about(row, "; ")} |`;
    }),
  ];
}

export function markdown(findings: Findings): string {
  const lines = [`## ${headline(findings)}`, "", findings.title, "", ...remarks(findings).map((line) => `> ${line}`)];
  for (const { heading, lead } of groups(findings.rows)) if (lead.length) lines.push("", `### ${heading.slice(0, -1)}`, "", ...table(lead));
  const alone = findings.rows.filter((row) => row.cell);
  if (alone.length) lines.push("", `<details><summary>By scenario${luck(alone)}</summary>`, "", ...table(alone), "", "</details>");
  return [...lines, "", NOTE, ""].join("\n");
}
