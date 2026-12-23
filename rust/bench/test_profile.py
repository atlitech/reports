"""python3 -m unittest discover -s rust/bench"""

import unittest

import profile_tables


class Instructions(unittest.TestCase):
    def test_parts_of_a_function_from_different_files_are_added(self):
        text = """
Ir
4,000 (100.0%)  PROGRAM TOTALS
2,000 (50.00%)  /src/crates/a/src/request.rs:<server[2f2eb78d6219aaab]::Reader>::token [/out/reports-server]
  800 (20.00%)  /rustc/1/library/core/src/iter.rs:<server[2f2eb78d6219aaab]::Reader>::token'2 [/out/reports-server]
  600 (15.00%)  /src/crates/a/src/main.rs:server::start [/out/reports-server]
  600 (15.00%)  ???:malloc [/usr/lib/libc.so.6]
"""
        few = """
1,000 (100.0%)  PROGRAM TOTALS
  600 (60.00%)  /src/crates/a/src/main.rs:server::start [/out/reports-server]
  400 (40.00%)  /src/crates/a/src/request.rs:<server[2f2eb78d6219aaab]::Reader>::token [/out/reports-server]
"""
        lines = profile_tables.instructions(few, text, 2)
        self.assertEqual(lines[0], "1,500 instructions per PDF")
        self.assertEqual([line.split() for line in lines[2:]], [["1,200", "80.0%", "<server::Reader>::token"], ["300", "20.0%", "malloc"]])


class Allocations(unittest.TestCase):
    FRAMES = ["[root]", "0x1: malloc (vg_replace_malloc.c:1)", "0x2: alloc (alloc.rs:9)", "0x3: with_capacity (vec.rs:5)",
              "0x4: reports_server::request::decode (request.rs:7)", "0x5: poll (harness.rs:3)"]

    def data(self, size, blocks):
        return {"ftbl": self.FRAMES, "pps": [{"tb": size, "tbk": blocks, "fs": [1, 2, 3, 4, 5]}, {"tb": 10, "tbk": 1, "fs": [1, 2, 5]}]}

    def test_the_servers_own_line_is_named(self):
        lines = profile_tables.allocations(self.data(1000, 1), self.data(5000, 41), 40)
        self.assertEqual(lines[0], "100 bytes in 1.0 allocations per PDF")
        self.assertEqual(len(lines), 3)  # what did not grow is not of the requests
        self.assertIn("request.rs:7 reports_server::request::decode > with_capacity", lines[2])

    def test_common_file_names_belong_to_the_server_only_with_its_name(self):
        data = {"ftbl": ["0x1: hyper::client::send (request.rs:7)"], "pps": [{"tb": 8, "tbk": 1, "fs": [0]}]}
        self.assertEqual(list(profile_tables.by_caller(data, set())), ["(a library) hyper::client::send"])


class Devtools(unittest.TestCase):
    def test_time_is_from_a_command_to_its_reply(self):
        log = [
            '    1.000 ->       50 {"id":1,"method":"Page.printToPDF","params":{}}',
            '    2.000 <-       30 {"method":"Page.loadEventFired","params":{}}',
            '    9.000 <-       40 {"id":1,"result":{"stream":"1"}}',
            '    9.500 ->       20 {"id":2,"method":"IO.read","params":{}}',
            '   10.000 <-  1398214 {"id":2,"result":{"data":"AAAA ~~~ AAAA"}}',
        ]
        lines = profile_tables.devtools(log)
        self.assertEqual(lines[0], "1 PDFs")
        self.assertEqual([line.split() for line in lines[2:]], [
            ["Page.printToPDF", "1.0", "8.00", "8.00", "50", "40"], ["IO.read", "1.0", "0.50", "0.50", "20", "1,398,214"],
            ["(event)", "Page.loadEventFired", "1.0", "0", "30"],
        ])
        self.assertEqual(profile_tables.devtools([]), ["No PDF in the log"])


if __name__ == "__main__":
    unittest.main()
