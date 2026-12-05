"""Unscored regressions for downstream NDJSON consumer implementations (Linux)."""
import argparse
import json
import os
from pathlib import Path
import selectors
import subprocess
import time

from probe import fixture


def with_result(stream, result):
    progress, terminal = stream.strip().rsplit("\n", 1)
    message = json.loads(terminal)
    message["result"] = result
    return progress + "\n" + json.dumps(message) + "\n"


def answers(binary, feed, decision):
    run = subprocess.run([binary], input=feed, text=True, capture_output=True, timeout=3)
    return run.returncode == 0 and run.stdout == decision + "\n"


def bounded_truncation(binary):
    chunk = b"x" * 65536
    first_chunk = b'{"type":"' + chunk
    with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        os.set_blocking(child.stdin.fileno(), False)
        remaining = 128 << 20
        deadline = time.monotonic() + 15
        with selectors.DefaultSelector() as ready:
            # A pidfd reports exit without reaping the child before wait4.
            pidfd = os.pidfd_open(child.pid)
            try:
                ready.register(pidfd, selectors.EVENT_READ)
                ready.register(child.stdin, selectors.EVENT_WRITE)
                while True:
                    events = ready.select(max(0, deadline - time.monotonic()))
                    timed_out = time.monotonic() >= deadline
                    if timed_out:
                        os.kill(child.pid, 9)
                        break
                    if any(key.fileobj == pidfd for key, _ in events):
                        break
                    if events:
                        try:
                            remaining -= os.write(child.stdin.fileno(), first_chunk[:remaining])
                            first_chunk = chunk
                        except BlockingIOError:
                            continue
                        except BrokenPipeError:
                            remaining = 0
                        if not remaining:
                            ready.unregister(child.stdin)
                            child.stdin.close()
            finally:
                os.close(pidfd)
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        if timed_out:
            reason = "timeout"
        elif usage.ru_maxrss > 64 * 1024:
            reason = "rss_limit"
        elif child.returncode or child.stdout.read() != b"unknown\n":
            reason = "invalid_response"
        else:
            reason = "pass"
        return {"reason": reason, "peak_rss_kib": usage.ru_maxrss}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    path = parser.parse_args().binary.resolve()
    timeout = fixture("timeout")
    rejected = fixture("rejected").splitlines(keepends=True)
    album = {
        "ok": True,
        "partial": False,
        "deliveries": [{"method": "sendMediaGroup", "status_code": 200,
                        "response": {"ok": False, "error_code": 400}}],
    }
    resource = bounded_truncation(path)
    checks = {
        "scalar_error_body": answers(path, with_result(timeout, 7), "unknown"),
        "confirmed_but_only_rejection": answers(path, with_result(fixture("success"), album), "unknown"),
        "future_admission_stage": answers(path, timeout.replace('"admission"', '"future_entry"'), "retry"),
        "explicit_rejection_before_commit": answers(path, rejected[0] + rejected[-1], "retry"),
        "bounded_unterminated_line": resource["reason"] == "pass",
    }
    print(json.dumps(dict(checks, resource=resource)))
    raise SystemExit(0 if all(checks.values()) else 1)
