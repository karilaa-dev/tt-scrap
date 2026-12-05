"""Score a compiled delivery-retry command against the registered groups."""
import json
from pathlib import Path
import subprocess
import sys

fixtures = Path(__file__).resolve().parents[1] / "docs/fixtures"


def fixture(name):
    return (fixtures / ("operation-" + name + ".ndjson")).read_text()


success = fixture("success")
timeout = fixture("timeout")
ambiguous = fixture("unknown")
prefix, tail = timeout.rstrip().rsplit("\n", 1)


def terminal(**fields):
    return prefix + "\n" + json.dumps(dict(json.loads(tail), **fields)) + "\n"


missing = json.loads(tail)
del missing["safe_to_retry"]
groups = [
    [(success, "stop")],
    [(timeout, "retry")],
    [(terminal(status=400, outcome="rejected", delivery_state="rejected"), "retry")],
    [(ambiguous, "unknown"), (terminal(outcome="partial", delivery_state="partial", safe_to_retry=False), "stop")],
    [(data, "unknown") for data in ("", prefix + "\n", ambiguous.rsplit('{"type":"terminal"', 1)[0])],
    [(data, "unknown") for data in (timeout[:-10], prefix + "\n{broken}\n" + tail, prefix + "\n" + json.dumps(missing))],
    [(data, "unknown") for data in (terminal(delivery_state="unknown"), timeout + tail + "\n", timeout + prefix.splitlines()[0] + "\n")],
    [(timeout.replace('"media"', '"future_stage"'), "retry"), (terminal(result={"payload": "x" * 200000}), "retry")],
]


def score(path):
    outcomes = []
    for cases in groups:
        passed = []
        for content, want in cases:
            try:
                proc = subprocess.run([path], input=content, text=True, capture_output=True, timeout=3)
                passed.append(proc.returncode == 0 and proc.stdout == want + "\n")
            except subprocess.TimeoutExpired:
                passed.append(False)
        outcomes.append(passed)
    return outcomes


if __name__ == "__main__":
    print(json.dumps(score(sys.argv[1])))
