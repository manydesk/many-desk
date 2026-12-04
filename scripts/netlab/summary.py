#!/usr/bin/env python3
# Table of a netlab results file: one row per case.
import json, sys

def way(s):
    if s.get("error"):
        return "FAIL " + str(s["error"])
    if s.get("relay"):
        return "relay/" + str(s.get("via"))
    return "direct"

for line in open(sys.argv[1] if len(sys.argv) > 1 else "/lab/out/results.jsonl"):
    r = json.loads(line)
    v, h = r["viewer"], r["host"]
    print(f'{r["case"]:22} {"OK  " if r["ok"] else "FAIL"}  viewer {way(v):18} host {way(h):18} open {v.get("open_ms")} ms  rtt {v.get("rtt_ms")} ms  {v.get("mbps")} Mbit/s')
