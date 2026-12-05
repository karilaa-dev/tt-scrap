"""Serve a single committed treatment tree and log bytes exposed to its worker."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

parser = argparse.ArgumentParser()
parser.add_argument("run", type=Path)
parser.add_argument("action", choices=("list", "read", "submit"))
parser.add_argument("paths", nargs="*")
args = parser.parse_args()
run = args.run
repo = run / "snapshot.git"


def git(*args):
    return subprocess.check_output(["git", "--git-dir", str(repo), *args])


def log(action, **fields):
    with (run / "access.jsonl").open("a") as stream:
        print(json.dumps(dict(action=action, **fields)), file=stream)


paths = git("ls-tree", "-r", "--name-only", "HEAD").decode().splitlines()
if args.action == "list":
    log("list")
    print("\n".join(paths))
elif args.action == "read":
    for name in args.paths:
        if name not in paths:
            sys.exit("unknown filename")
        blob = git("show", "HEAD:" + name)
        log("read", path=name, size=len(blob), sha256=hashlib.sha256(blob).hexdigest())
        sys.stdout.buffer.write(blob)
else:
    blob = sys.stdin.buffer.read()
    with (run / "main.go").open("xb") as output:
        output.write(blob)
    log("submit", sha256=hashlib.sha256(blob).hexdigest())
