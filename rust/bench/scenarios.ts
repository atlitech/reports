/** The documents that are measured, and the pods. */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { REPOSITORY, WORK } from "./containers.ts";

type Scenario = {
  fixture: string;
  /** Of the pod. */
  memory: string;
  /** Seconds. The first PDF is all the warm-up that a document of seconds needs. */
  warmup: number;
  seconds: number;
  /** For the counts: the bytes of its PDF, and how many requests to count. */
  pdf: number;
  requests: number;
};

/** A document of each kind. */
export const SCENARIOS = {
  short: { fixture: "invoice", memory: "1g", warmup: 1.5, seconds: 6, pdf: 69_600, requests: 200 },
  images: { fixture: "assets", memory: "1g", warmup: 2, seconds: 8, pdf: 694_733, requests: 50 },
  scripted: { fixture: "chart", memory: "1g", warmup: 2, seconds: 7, pdf: 62_334, requests: 200 },
  long: { fixture: "long-table", memory: "2g", warmup: 0, seconds: 5, pdf: 7_186_708, requests: 40 },
} satisfies Record<string, Scenario>;

export type Document = keyof typeof SCENARIOS;
export const DOCUMENTS = Object.keys(SCENARIOS) as Document[];
export const CPUS = ["0.5", "1", "2"] as const;

/** A document and a pod's CPUs, such as `short@0.5`. */
export type Cell = `${Document}@${string}`;

export const SETS: Record<"quick" | "change" | "full", Cell[]> = {
  /** Each kind that is quick to measure, at the sizes small pods have. */
  quick: ["short@0.5", "images@1", "scripted@1"],
  /** What the workflow measures of every change, side by side: 1 GB of Chrome in "long" shows what no other does. */
  change: ["short@0.5", "short@1", "images@1", "scripted@1", "long@2"],
  full: DOCUMENTS.flatMap((document) => CPUS.map((cpus): Cell => `${document}@${cpus}`)),
};

const html = (document: Document) => readFileSync(join(REPOSITORY, "benchmarks/fixtures", `${SCENARIOS[document].fixture}.html`), "utf8");

/** The file with the request for a document. */
export function requestBody(document: Document): string {
  const path = join(WORK, "bodies", `${SCENARIOS[document].fixture}.json`);
  const margins = { top: 0.4, bottom: 0.4, left: 0.4, right: 0.4 };
  const signal = document === "scripted" ? { waitForSignal: "reportReady", waitTimeoutSeconds: 20 } : {};
  const body = JSON.stringify({ html: html(document), options: { paperSize: "a4", margins, printBackground: true, ...signal } });
  // Another container may be reading it.
  if (!existsSync(path) || readFileSync(path, "utf8") !== body) {
    mkdirSync(join(WORK, "bodies"), { recursive: true });
    writeFileSync(path, body);
  }
  return path;
}

/** The lengths of the document's data: URLs of images, which Chrome repeats in its network events. */
export const imageUrls = (document: Document) => [...html(document).matchAll(/data:image\/[^"')\s]+/g)].map(([url]) => url.length).join(",");
