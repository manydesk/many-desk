#!/usr/bin/env bash
# Every pair of network profiles: matrix.sh <out dir>  (env passed on to netlab.sh)
P=${PROFILES:-"cone sym noudp tcp443 udpturn"}
export OUT=$1; mkdir -p "$OUT"; rm -f "$OUT/results.jsonl"
for h in $P; do for v in $P; do /src/scripts/netlab/netlab.sh case $h $v >/dev/null; done; done
python3 /src/scripts/netlab/summary.py "$OUT/results.jsonl"
