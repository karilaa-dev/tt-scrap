#!/usr/bin/env bash
# Use the packaged entrypoint in isolation. Invalid configuration must stop
# before storage initialization or any attempt to connect to a database.
set -euo pipefail

image=${1:?image tag required}
binary=${2:?path to binary inside image required}
container=$(docker create --network none --env TT_SCRAP_API_KEY= "$image")
trap 'docker rm -f "$container" >/dev/null' EXIT

status=0
output=$(docker start --attach "$container" 2>&1) || status=$?
printf '%s\n' "$output"
test "$status" -eq 1
[[ "$output" == *'"error":"invalid configuration: TT_SCRAP_API_KEY"'* ]]

# A cached build can start correctly while serving an older API contract.
docker cp "$container:$binary" - | tar -xOf - | python3 -c '
from pathlib import Path
import sys
if Path("openapi.json").read_bytes() not in sys.stdin.buffer.read():
    sys.exit("The image does not contain the current openapi.json")
'
