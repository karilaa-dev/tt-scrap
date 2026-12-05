# Repository context audit

**Keep the repository’s default agent context empty.** For the tested delivery client task, the full Markdown bundle and the operation protocol alone each improved the registered median by one point. The retention threshold was two. The other eleven Markdown files had zero content reads.

## Inventory and changes

The original root Git tree contained 12 Markdown files totaling 147,912 bytes, including the license and third-party notices. It contained zero agent instruction, skill or Cursor rule files. The original Markdown paths now total 39,870 bytes, a reduction of 108,042 bytes (73.0%). These counts exclude the newly requested audit and evidence. The redundant TikTok identity guide was removed. Its live-test entry point moved into CONTRIBUTING. Public client instructions, rollout and rollback procedures, source provenance, legal notices and dated incident evidence retain independent human audiences.

The [file inventory](files.tsv) gives before/after bytes. The [claim inventory](claims.tsv) classifies 355 original claim groups with source line ranges, evidence and disposition. There are 194 restatements, 45 enforceable groups and 39 judgment calls. Another 77 groups are human-only material, including legal text and historical observations. The [supplement](supplement.tsv) inventories first-party ignored experiment and release files, the architecture diagram, the public API overview and the environment template. Ignored scratch copies and the independent p3-stack and instagrapi-login-research repositories live outside the root Git history.

CI now exercises protected routes and OpenAPI coverage, rejects malformed operation and import requests, checks device catalog invariants, and compares rejected and partial delivery fixtures to the real handler. It also executes the Swarm replacement, rollback and shutdown checks. These checks run without live accounts or Telegram sends.

## Blinded scorecard

| Available standalone Markdown | Bytes | Three registered scores /10 | Median | Sensitivity median | Median uncached input tokens |
| --- | ---: | --- | ---: | ---: | ---: |
| A · Full | 147,912 | 6, 6, 6 | 6 | 8 | 24,640 |
| B · Operation protocol | 8,682 | 6, 6, 6 | 6 | 8 | 26,043 |
| C · None | 0 | 5, 6, 5 | 5 | 8 | 38,846 |

Nine independent GPT-6.2-Astra sessions used the same task and tool interface, three randomized blocks, and three parentless Git commits based on d9ebe6f. The root trees differ only in the selected Markdown paths. Workers could list and read from their private immutable Git snapshot and submit a single file. They could inspect source, examples and existing tests. Compilation and grading ran after submission. The registration and probe hashes were recorded at 08:45:09 UTC, before the first worker call at 08:45:27 UTC on 2026-12-05. [Registration](protocol.md) · [Per-run scores](scorecard.tsv)

A separate GPT-6.2-Sol judge saw nine relabeled diffs and stripped-of-VCS-metadata binaries, exercised the binaries, and locked its two binary ratings per sample before the condition key was joined. The judge used separation of parsing responsibilities and observed contradictions when awarding maintainability. Thus one point has a subjective component. The remaining eight points came from registered black-box probe groups. All nine artifacts built. Rebuilding from the archived diffs reproduced their binary hashes and results.

## Actual exposure

All six A/B sessions opened the operation protocol. No worker opened the README, CONTRIBUTING, either legal Markdown file, or any other file under docs ending in .md. There were zero repository skills to open. The protocol supplied 8,682 bytes per A/B run. A tool read is evidence of access; output filtering, truncation and model attention prevent an exact count of consumed document tokens. Median uncached input above is total session input less cached input, including source inspection and harness messages. The minimal condition incurred more uncached input on this task.

The tool-call transcripts show reads confined to each worker’s handle, with one missing-protocol lookup in C and one unsuccessful readback of a submitted command. No worker accessed the condition key, rubric, grading probes, judge, peer submissions or evolving checkout. Global skill descriptions were present in common harness messages. No worker opened a skill. Isolation used separate model sessions and Git object stores with transcript verification on a shared host. [Read and token counts](exposure.tsv) · [Tool-call records, access logs, diffs and ratings](evidence.tar.gz)

All three C workers opened the public OpenAPI schema. It contains explicit prose about ambiguous retries. Four of six A/B workers also opened it. Every worker read the existing operation examples and server implementation. The HTML architecture diagram was available in every snapshot and received zero reads. This experiment isolates the incremental value of discoverable Markdown given those other sources. It cannot establish how workers would perform without domain knowledge, or what the rollout guide contributes to a deployment task.

## What changed the scores

The registered rejection and partial cases were synthesized by editing a timeout record. They retained incompatible status, error, result or event-history evidence. The large-record case also replaced the expected error envelope with an unrelated object. All nine rejected the first two synthetic cases. The apparent primary advantage for A/B came from accepting the malformed large error body. On a separate malformed-error probe, all six A/B binaries printed `retry` for a scalar result, while all three C binaries printed `unknown`. Attribution to a particular sentence would require a separate intervention.

The registered results stand. A separately labeled sensitivity pass substituted real handler-backed rejection and partial streams and grew the error message inside a valid envelope. All nine passed all eight automated groups. The corrected totals were 8/8/8, 8/8/8 and 8/9/8 respectively. This left the pruning decision unchanged. With one task and three replicates per condition, individual file effects and deployment-task performance remain unmeasured.

The [consumer regressions](consumer_regressions.py) exercise five recurring misses. Process-exit measurements put all nine above the 64 MiB bound on an unterminated record. [Peak RSS by artifact](resource.tsv) Six trusted a scalar error result, four accepted contradictory album evidence, three rejected a future admission stage and two rejected an explicit terminal rejection before commit. These probes exercise the client artifacts. The service-side regression tests use real requests to check the server’s actual public contract. No evaluation submission was installed as a product command.

## Verification and replay

`make check` passed with disposable PostgreSQL 18.7, including the full race-enabled suite and production build. The Swarm tests and staticcheck passed. The baseline govulncheck run flagged GO-2026-6865 in github.com/klauspost/compress v1.20.1. With that indirect dependency updated to v1.20.2, the shipping branch passed a fresh PostgreSQL-backed `make check lint` and govulncheck reported zero affected symbols.

From the root, run `python3 -B audit/replay.py --stress` on Linux with Go to rebuild every submitted artifact and compare individual probe outcomes. Binary hash reproduction used Go 1.27.4 on linux/amd64. To conduct a new trial, `python3 audit/prepare.py /path/to/new-private-directory` creates nine opaque handles in launch order. Use the registered task, one fresh session per handle, and the worker interface. Keep the key outside the judge packet until ratings are locked.
