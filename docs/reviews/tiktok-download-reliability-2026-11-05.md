# TikTok download reliability investigation, November 5, 2026

The production investigation counted 122 preparation-stage upstream timeouts near the 60-second download limit. At the investigation baseline (`91b9aec`), a stalled source could exhaust the budget before another source ran. The incident evidence did not identify a responsible route or network phase.

Local fixtures reproduced that failure and showed a successful alternate after adding stall limits. The original review ran `make check` and `make lint`, including race tests and isolated PostgreSQL 18 schemas. Live account and Telegram tests were disabled. The change’s effect on production incident rates was unmeasured.
