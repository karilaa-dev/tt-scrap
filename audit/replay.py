"""Rebuild blinded artifacts and check their recorded probe results."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

HERE = Path(__file__).resolve().parent


def run(sample, archive, dest, stress):
    label = sample["blind_id"]

    def member(name):
        return archive.extractfile(label + "/" + name).read()

    work = dest / label
    work.mkdir()
    subprocess.run(["git", "apply", "--no-index", "-"], cwd=work,
                   input=member("change.diff"), check=True)
    binary = work / "candidate"
    env = dict(os.environ, CGO_ENABLED="0", GO111MODULE="off")
    subprocess.run(["go", "build", "-trimpath", "-buildvcs=false", "-ldflags=-buildid=",
                    "-o", binary, work / "cmd/delivery-retry/main.go"], cwd=work, env=env, check=True)
    identical = hashlib.sha256(binary.read_bytes()).hexdigest() == sample["binary_sha256"]
    recorded = json.loads(member("scores.json"))
    checks = [("probe", "primary"), ("sensitivity", "sensitivity")]
    if stress:
        checks.append(("consumer_regressions", "unscored"))
    for script, column in checks:
        proc = subprocess.run([sys.executable, "-B", HERE / (script + ".py"), binary],
                              capture_output=True, text=True)
        if proc.returncode not in ((0, 1) if column == "unscored" else (0,)):
            raise RuntimeError(proc.stderr)
        actual = json.loads(proc.stdout)
        if column == "unscored":
            resource = actual.pop("resource")
            if resource["reason"] != "rss_limit":
                raise ValueError(f"{label}: unexpected resource outcome {resource}")
        if actual != recorded[column]:
            raise ValueError(f"{label}: {column} results differ")
    print(label, "probes reproduced,", "identical binary" if identical else "different build hash")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stress", action="store_true", help="also repeat Linux resource probes")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as dest, tarfile.open(HERE / "evidence.tar.gz") as archive:
        with (HERE / "scorecard.tsv").open() as scorecard:
            for sample in csv.DictReader(scorecard, delimiter="\t"):
                run(sample, archive, Path(dest), args.stress)
