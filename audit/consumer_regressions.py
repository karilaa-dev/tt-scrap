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
    # Stream an invalid 128 MiB record from a fixed buffer. Check peak resident
    # memory, including when the parser returns after just the first few KiB.
    chunk = b"x" * 65536
    with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        child.stdin.write(b'{"type":"')
        child.stdin.flush()
        os.set_blocking(child.stdin.fileno(), False)
        remaining = 128 << 20
        end = time.monotonic() + 15
        try:
            with selectors.DefaultSelector() as writable:
                writable.register(child.stdin, selectors.EVENT_WRITE)
                while remaining and child.poll() is None:
                    if time.monotonic() >= end:
                        return False
                    status = Path(f"/proc/{child.pid}/status").read_text()
                    peaks = [int(line.split()[1]) for line in status.splitlines()
                             if line.startswith("VmHWM:")]
                    if peaks and peaks[0] > 64 * 1024:
                        return False
                    if writable.select(timeout=0.25):
                        try:
                            remaining -= os.write(child.stdin.fileno(), chunk[:remaining])
                        except (BlockingIOError, InterruptedError):
                            continue
                        except BrokenPipeError:
                            break
            child.stdin.close()
            child.wait(timeout=3)
            return child.returncode == 0 and child.stdout.read() == b"unknown\n"
        except subprocess.TimeoutExpired:
            return False
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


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
    checks = {
        "scalar_error_body": answers(path, with_result(timeout, 7), "unknown"),
        "confirmed_but_only_rejection": answers(path, with_result(fixture("success"), album), "unknown"),
        "future_admission_stage": answers(path, timeout.replace('"admission"', '"future_entry"'), "retry"),
        "explicit_rejection_before_commit": answers(path, rejected[0] + rejected[-1], "retry"),
        "bounded_unterminated_line": bounded_truncation(path),
    }
    print(json.dumps(checks))
    raise SystemExit(0 if all(checks.values()) else 1)
