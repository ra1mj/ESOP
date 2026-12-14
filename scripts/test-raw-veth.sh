#!/usr/bin/env bash
# Test exclusively against two veth pairs in a new, private Linux network
# namespace. No caller-selected interfaces or routes enter this namespace.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Linux ]] || { echo 'requires Linux with unshare and iproute2' >&2; exit 2; }
command -v ip >/dev/null
command -v unshare >/dev/null
binary=$("${CARGO:-cargo}" test --locked --release -p esop-ethercat-linux-port --test raw_veth \
    --no-run --message-format=json | python3 -c '
import json,sys
paths=[row["executable"] for row in map(json.loads,sys.stdin)
       if row.get("executable") and row.get("target",{}).get("name")=="raw_veth"]
if len(paths)!=1: sys.exit("expected one raw_veth test binary")
print(paths[0])')
runner=()
if [[ $(id -u) != 0 ]]; then runner=(sudo -n); fi
exec "${runner[@]}" unshare --net -- "$binary" --ignored --nocapture
