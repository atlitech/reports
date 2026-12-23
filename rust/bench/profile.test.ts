import { describe, expect, test } from "bun:test";
import { allocations, byCaller, devtools, instructions } from "./profile_tables.ts";
import { readTrace } from "./trace.ts";

/** The columns of a table's lines. */
const columns = (lines: string[]) => lines.map((line) => line.trim().split(/ +/));

test("instructions of a function are added from all its files and levels", () => {
  const few = `
1,000 (100.0%)  PROGRAM TOTALS
  600 (60.00%)  /src/crates/a/src/main.rs:server::start [/out/reports-server]
  400 (40.00%)  /src/crates/a/src/request.rs:<server[2f2eb78d6219aaab]::Reader>::token [/out/reports-server]
`;
  const many = `
Ir
4,000 (100.0%)  PROGRAM TOTALS
2,000 (50.00%)  /src/crates/a/src/request.rs:<server[2f2eb78d6219aaab]::Reader>::token [/out/reports-server]
  800 (20.00%)  /rustc/1/library/core/src/iter.rs:<server[2f2eb78d6219aaab]::Reader>::token'2 [/out/reports-server]
  600 (15.00%)  /src/crates/a/src/main.rs:server::start [/out/reports-server]
  600 (15.00%)  ???:malloc [/usr/lib/libc.so.6]
`;
  const [total, , ...rows] = instructions(few, many, 2);
  expect(total).toBe("1,500 instructions per PDF");
  expect(columns(rows)).toEqual([["1,200", "80.0%", "<server::Reader>::token"], ["300", "20.0%", "malloc"]]);
});

describe("allocations", () => {
  const data = (bytes: number, blocks: number) => ({
    ftbl: ["[root]", "0x1: malloc (vg_replace_malloc.c:1)", "0x2: alloc (alloc.rs:9)", "0x3: with_capacity (vec.rs:5)", "0x4: reports_server::request::decode (request.rs:7)", "0x5: poll (harness.rs:3)"],
    pps: [{ tb: bytes, tbk: blocks, fs: [1, 2, 3, 4, 5] }, { tb: 10, tbk: 1, fs: [1, 2, 5] }],
  });

  test("name the server's own line", () => {
    const lines = allocations(data(1000, 1), data(5000, 41), 40);
    expect(lines[0]).toBe("100 bytes in 1.0 allocations per PDF");
    expect(lines).toHaveLength(3); // what did not grow is not of the requests
    expect(lines[2]).toContain("request.rs:7 reports_server::request::decode > with_capacity");
  });

  test("are the server's in a file with a common name only if the function is", () => {
    expect([...byCaller({ ftbl: ["0x1: hyper::client::send (request.rs:7)"], pps: [{ tb: 8, tbk: 1, fs: [0] }] }, new Set()).keys()]).toEqual(["(a library) hyper::client::send"]);
  });
});

test("the time of a DevTools command is until its reply", () => {
  const [pages, , ...rows] = devtools(`
    1.000 ->       50 {"id":1,"method":"Page.printToPDF","params":{}}
    2.000 <-       30 {"method":"Page.loadEventFired","params":{}}
    9.000 <-       40 {"id":1,"result":{"stream":"1"}}
    9.500 ->       20 {"id":2,"method":"IO.read","params":{}}
   10.000 <-  1398214 {"id":2,"result":{"data":"AAAA ~~~ AAAA"}}
`);
  expect(pages).toBe("1 PDFs");
  expect(columns(rows)).toEqual([
    ["Page.printToPDF", "1.0", "8.00", "8.00", "50", "40"], ["IO.read", "1.0", "0.50", "0.50", "20", "1,398,214"],
    ["(event)", "Page.loadEventFired", "1.0", "0", "30"],
  ]);
  expect(devtools("")).toEqual(["No PDF in the log"]);
});

test("a trace has the commands of finished pages, and repeats once", () => {
  const { pages, events, browser } = readTrace(`
  1.0 ->  9 {"id":1,"method":"Target.createTarget","params":{}}
  1.1 <-  9 {"method":"Target.attachedToTarget","params":{"sessionId":"A"}}
  1.2 ->  9 {"id":2,"method":"Page.enable","sessionId":"A","params":{}}
  1.3 ->  9 {"id":3,"method":"Page.enable","sessionId":"NEXT","params":{}}
  1.4 ->  9 {"id":4,"method":"IO.read","sessionId":"A","params":{}}
  1.5 ->  9 {"id":5,"method":"IO.read","sessionId":"A","params":{}}
  1.6 <-  9 {"method":"Page.loadEventFired","params":{},"sessionId":"A"}
  1.7 ->  9 {"id":6,"method":"IO.close","sessionId":"A","params":{}}
`);
  expect(pages).toEqual(["Page.enable IO.read IO.close"]);
  expect(events).toBe("Page.loadEventFired Target.attachedToTarget");
  expect(browser).toBe("Target.createTarget");
});
