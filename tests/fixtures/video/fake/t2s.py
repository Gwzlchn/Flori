#!/usr/bin/env python3
"""Fake t2s.py for video-fetch tests. Converts the sample traditional characters and appends
`t2s` to fake-t2s.log beside the output step directory."""

import json
import pathlib
import sys

in_json, out_json = sys.argv[1], sys.argv[2]
table = str.maketrans("這個標題說廣", "这个标题说广")
texts = json.loads(pathlib.Path(in_json).read_text(encoding="utf-8"))
converted = [t.translate(table) for t in texts]
pathlib.Path(out_json).write_text(json.dumps(converted, ensure_ascii=False), encoding="utf-8")
log = pathlib.Path(out_json).resolve().parent.parent / "fake-t2s.log"
with log.open("a", encoding="utf-8") as fh:
    fh.write("t2s\n")
