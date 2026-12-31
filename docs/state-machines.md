# Architecture and state machines

A request can outlive a client, share work with another request, change account health and commit a message remotely. Those operations need different owners. A transfer finishing does not imply that Telegram accepted it. A caller timing out does not imply that its account failed.

## Design decisions

| What the caller needs | Where to make a change | What to verify |
| --- | --- | --- |
| One answer about whether a send can be retried | Keep the attempt counter, commit barrier and frozen terminal in [operation](../src/operation.rs). Interpret the upstream receipt in [Telegram](../src/telegram/client.rs). | A late acknowledgement cannot change the first terminal. An unacknowledged commit never permits a replay. |
| Fast repeat requests without stale download links | [Metadata](../src/platform/service.rs) owns coalescing and bounded refresh. [Assets](../src/model.rs) checks a response under one cache lock. | A valid hit needs no upstream call. Expired media gets one refresh. Concurrent callers converge on a valid result. |
| Early uploads and limited memory | [Shared downloads](../src/download/shared.rs) own subscriptions. The [spool](../src/spool.rs) owns byte visibility and reclamation. | A late follower gets the complete file or starts an independent transfer. Never expose a gap or release an unverified tail. |
| Predictable recovery when upstreams fail | Keep health on the affected identity, proxy or account. A lease records an outcome and returns capacity on drop. | Cancel at each wait point. Check permits, cooldowns, checkpoint ownership and the next request. |
| A reproducible change without live services | The [endpoint registry](../src/endpoint.rs), [OpenAPI contract](../openapi.json), [wire fixtures](fixtures) and [local test support](../src/test_support.rs) are executable examples. | Run the affected module, then `make check`. Use `make test-db` locally for SQL behavior. |

The tables below inventory the service's stateful decisions. A named variant is useful when events can arrive out of order, a retry changes what is legal, or a transition has side effects. For a linear sequence, Rust ownership, a bounded loop or a drop guard can enforce the whole transition. The state stays with the resource it protects. There is no global dispatcher or additional runtime dependency.

## Process, connection and HTTP request

| Owner | Transitions and invariants |
| --- | --- |
| [Executable](../src/main.rs) and [configuration](../src/config.rs) | `healthcheck` makes a bounded readiness request and exits. Normal startup validates configuration and storage, acquires schema ownership, loads Instagram accounts, prepares TikTok identities, then binds the listener. Errors unwind opened pools. |
| [Server](../src/main.rs) | A signal or loss of ownership stops acceptance. Drain HTTP tasks for up to 30 seconds, cancel remaining work, close Instagram and stop the identity writer. The final writer wait is bounded to 10 seconds. Lost ownership and failed saves surface as errors. |
| [HTTP/1 connection](../src/connection.rs) | `HeaderPhase` distinguishes a 5-second read from a 90-second keep-alive wait. A blocked write arms an independent 30-second timer. Progress resets it. Drain requests graceful shutdown. |
| [Admission](../src/endpoint.rs) and [handler](../src/api/mod.rs) | Classify once into a static log label and a typed route. Validate operation headers, method, authentication and any required body before dispatch. `Admitted` is an immediate reply, an asset token or an action with parsed fields. A small known-length leftover body may be drained within 250 ms. Otherwise the connection closes. |
| [Public response](../src/api/response.rs) | Select JSON, already encoded bytes or an asset. The log follows the response through completion or drop. A streamed request emits progress and one terminal line on normal completion. Disconnects can prevent that line from reaching a client. Logs use the route template even for malformed asset paths. |
| [Readiness](../src/api/mod.rs) | Liveness only indicates a running process. Readiness reflects configured Instagram backend availability and a running TikTok pool. A temporary checkpoint outage can reject identity work while readiness still succeeds. |
| [Gates](../src/cache.rs) and [transport](../src/net.rs) | Take an available slot, wait within the queue bound or reject overload. A permit follows its work. A lazy client shard is reused after construction. Per-origin capacity is held through the response body. Cancellation drops guards and returns capacity. |

## Operation and delivery safety

The [client protocol](tiktok-operation.md) defines the public status, attempt cursor, delivery state and retry flag. There are three separate lifetimes.

1. [Operation](../src/operation.rs) distinguishes untracked work, an individual request and a group of subscribers. A budgeted request starts `Active` with a monotonic deadline and a cursor from 1 to 3. Only one observer can attach. `finish` freezes the first `Terminal` across all clones and releases the observer. A late retry, rejection or confirmation cannot rewrite it.
2. [Shared retry group](../src/operation/shared.rs) distinguishes checking capacity from charging an attempt. Each request stays active or is evicted with its own error. The worker can continue for eligible subscribers. It calls back into the transfer only after releasing the membership lock.
3. [SendPhase](../src/operation/delivery.rs) tracks what may already have reached Telegram. A buffered request commits before sending. A streaming request commits at the withheld tail. If progress is enabled, the response stream must advance past the commit frame within the budget before the send can proceed. This is a local ordering barrier, never proof of receipt by a human or remote client.

| Internal phase | Next valid event | Delivery result if interrupted |
| --- | --- | --- |
| `Preparing` | Start streaming or commit a buffered request | `not_started` |
| `Streaming` | Retry while uncommitted, receive an explicit rejection, or commit verified bytes | `uncommitted` |
| `AwaitingAck` | Confirm or reject. A second commit is blocked. | `unknown` |
| `Confirmed` | Finish successfully or commit the next album batch | `partial` on failure, `confirmed` on success |
| `AwaitingNextAck` | Return to confirmed on success. Rejection preserves prior successes. | `partial` |
| `Rejected` or `Partial` | Finish. No more sends on this operation. | `rejected` or `partial` |

Only a failed `not_started`, `uncommitted` or `rejected` outcome permits a duplicate-safe retry. An incomplete response after invoking delivery requires reconciliation. A retry cursor is not an idempotency key.

## Routing, metadata and caches

| Owner | Transitions and invariants |
| --- | --- |
| [Validation](../src/validation.rs) and [resolution](../src/platform/resolve.rs) | Resolve an automatic target from the source or follow the fixed platform route. Select URL, extraction ID or TikTok audio video ID. Resolve supported links directly or through bounded redirects. A cached extraction cannot request a refresh by ID. |
| [Platform service](../src/platform/service.rs) | Resolve a canonical key, claim a lookup, normalize, validate referenced assets and publish a live extraction. Explicit refresh bypasses the saved value. An expired reference allows one replacement lookup. Music reuse only requires its own assets. Instagram chooses app or legacy according to configuration and eligible failures. |
| [Memo and cache](../src/cache.rs) | A claim returns a cached value, a follower or the fetch leader. Followers observe loading and completion. Dropping a leader releases the key for re-election. A successful result can be cached. Expiry and least-recently-used capacity are independent reasons for eviction. |
| [Expiry index](../src/cache/expiry.rs) | Nondecreasing deadlines append to an ordered list. The first out-of-order deadline promotes the live entries to a heap. Both forms remove the earliest expiry and update backlinks on replacement and eviction. |
| [TikTok detail](../src/tiktok/detail.rs) and [normalization](../src/platform/normalize.rs) | Distinguish empty fields, objects and arbitrary-precision number tokens. Scan a bounded list for a matching ID, drain the remaining JSON and require a complete document. Normalize a playable rendition or complete carousel, create public references with no upstream URL or account data in the response. |
| [Instagram response](../src/instagram/response.rs) | Parse every record before accepting metadata or acting on account restrictions. Classify the result as success or an evidenced failure. Missing or malformed data alone cannot invalidate a session. |
| [Pinterest](../src/pinterest/mod.rs) and [Pin normalization](../src/platform/normalize/pinterest.rs) | Resolve trusted share redirects, coalesce by Pin ID and rotate available routes. Check the requested Pin's visibility and identity. Supplement incomplete video data from the public page. Register complete ordered items after validating the selection. |
| [X guests](../src/x/mod.rs) and [post normalization](../src/platform/normalize/x.rs) | Rotate over available shared routes. Serialize guest activation per route and clear only the rejected token. X throttling pauses that route for X alone. Validate the post ID and every attachment before registering assets. X and Twitter aliases share a cache entry by post ID. |
| [Assets](../src/model.rs) | A batch registers private routes behind opaque IDs. A hit touches the relevant live entries. Eviction or expiry invalidates future lookups. A reference already held by a transfer remains usable. |

## TikTok scheduling and persistence

| Owner | Transitions and invariants |
| --- | --- |
| [Preparation](../src/identity/preparation.rs) | `Idle → Running → Completed` or `Failed`. A second start joins an existing run. A completed, fully registered pool skips work. A missing registration allows a new run. The run guard wakes waiters even on early exit. |
| [Schedule](../src/identity/mod.rs) and [lease](../src/identity/lease.rs) | A slot is cooling, leased, reserved for a pinned caller or free. A cancelled reservation returns its place. Dropping a lease records cancellation, success, proxy failure, identity failure or unrelated failure and wakes eligible waiters. A late success cannot erase newer proxy failures. CDN reads can share transport without an exclusive app lease. |
| [Session](../src/tiktok/session.rs) and [client](../src/tiktok/client.rs) | Registration binds the device and invalidates stale seed state. A missing, future-dated or expired seed requires refresh. A valid seed is reusable for less than one hour. Account fallback is gated by configuration and restricted-content results. |
| [Failure classification](../src/tiktok/failure.rs) | Explicit identity rejection permits recreation. Signature rejection permits refresh. Recovery consumes retry budget. Other failures follow their own public error and health rules. Optional cover work must not spend a required retry. |
| [Writer](../src/identity/store.rs) | Acquire the advisory lock and ownership token before serving. `Ready` permits identity work. `Reconnecting` or `Unwritable` gates new work while retaining dirty state. Wake on changes or back off from 1 to 30 seconds. Only acknowledge versions actually saved. A changed token or competing owner makes `Lost` terminal and triggers shutdown. |

## Instagram accounts and imports

| Owner | Transitions and invariants |
| --- | --- |
| [Registry](../src/instagram/pool.rs) | Choose the least loaded eligible account within the active window. Disabled accounts free a place for reserves. Metadata slots move from `Open` to `Draining` during replacement, then reopen on guard release. An existing signed media URL uses a separate pinned download limit. Closing the registry wakes waiters. |
| [Health](../src/instagram/health.rs) and [client](../src/instagram/client.rs) | Availability is disabled, cooling until a deadline, or ready. Cooldowns only extend. Rejecting a stale session cannot disable its replacement. Renewal is serialized, and its gate remembers a recent success or a failure with the remaining wait. |
| [Response policy](../src/instagram/response.rs) | Decide retry, stop, expiry, disable and retry, or disable and stop. Expiry permits one eligible renewal. A verification challenge stops the request. Preserve an evidenced throttle even if a caller disconnects. |
| [Login](../src/instagram/login.rs), [session](../src/instagram/session.rs) and [cookie scopes](../src/cookies.rs) | Validate a candidate in a fresh context, check the expected user and publish only a verified session. Browser cookies belong only to a verified browser session. A password response may finish directly or require a supported second step. Reject unsupported verification. Observe cookie updates only within the appropriate domain and path. |
| [Import](../src/instagram/import.rs) | Serialize imports, classify new, duplicate and changed rows, and pause metadata while replacing a session. Rate limits and verification requirements stop the batch and mark remaining rows skipped. A spawned save retains the pause until stored and in-memory state agree. |
| [Persistence](../src/instagram/store.rs) | Queue health changes and remove only the exact committed snapshot. A newer restriction stays queued. A recorded attempt owns one completion ID. Finishing consumes it, while dropping an unfinished attempt records interruption. Close waits for tracked work. |

## Transfers, media and Telegram

| Owner | Transitions and invariants |
| --- | --- |
| [Batch](../src/download/mod.rs) | Bind an app identity, CDN transport, pinned Instagram account, X or Pinterest proxy, or direct route. Try candidates within size, idle, retry and operation limits. Required concurrent item failures can trigger a single `Initial → Recovered` pass. Return the final lease outcome once. |
| [Redirects](../src/media/redirects.rs) | Validate each unsigned request before sending it. X accepts HTTPS only on `pbs.twimg.com` and `video.twimg.com`. Pinterest checks its HTTPS image and video host allowlist on each hop. Instagram requires HTTPS throughout. TikTok CDN redirects require HTTPS and exclude app hosts. Legacy transfers cannot downgrade from HTTPS. Signed requests stay with their platform client. |
| [Range planner](../src/download/ranges.rs) | Prefer a whole transfer for streaming. A range probe must have consistent bounds, size and a strong ETag before parts can be combined. Weak validators fall back to a whole transfer and suppress probes for the original and final hosts for ten minutes. Parallel parts borrow spare capacity. |
| [Shared download](../src/download/shared.rs) | Key by asset, effective byte limit and budget mode. Join a current worker, lead a new one or read independently after reclamation. `Waiting → Streaming → Complete` permits completion without an early announcement. A retry advances the generation and clears the previous file. Once shared, all later generations keep their prefixes. The last subscription cancels the worker. |
| [Spool lifecycle](../src/spool.rs) | `Writing → Sealed → Verified`. Errors and unfinished writer drops fail the buffer and wake readers. Publish only the contiguous prefix. Reserve disk ranges before blocking writes. Overlap, cancellation or outstanding writes cannot produce a verified file. Sealing allows validation, and verification unlocks the withheld final byte. |
| [Memory budget](../src/spool.rs) | Reserve a known file length once and grow only its segment metadata. Unknown lengths grow with the payload. When a rounded increment exceeds the shared budget, try the exact requirement before spilling. The last outstanding byte slice releases the reservation. |
| [Spool storage](../src/spool.rs) and [MP4 scanning](../src/spool/movie.rs) | Writable segments become ready memory, spill through a guarded copy, or start on disk. Exclusive streaming can reclaim safe movie payload prefixes. Shared readers retain them. Reclaimed buffers reject new full readers. The incremental MP4 scanner records dimensions, invalid data or an unparsed result for [bounded container inspection](../src/media/mp4.rs). |
| [Image processor](../src/media/images.rs) | Acquire a worker, inspect the header, reserve decoded memory and validate the full image. Apply the same policy to contiguous, fragmented and disk inputs. Keep eligible original bytes or convert to JPEG with the mode's orientation, dimensions, padding and size rules. Blocking jobs own their permits through completion. |
| [Telegram plan](../src/telegram/plan.rs) and [preparation](../src/telegram/prepare.rs) | Resolve media, document or audio and validate fields before transfer. Prepare an album in source order. A suitable single file may start uploading while its transfer runs. Unknown lengths and conversions can complete in a buffer first. |
| [Thumbnails](../src/telegram/thumbnail.rs) | Cache hit, wait on a flight or become publisher. A flight leaves loading with a ready thumbnail or a miss. A dropped publisher wakes waiters. Prefetch is optional and follows shutdown. Streaming allows 50 ms for a pending thumbnail after the video starts arriving. X uses the configured thumbnail timeout to allow for full-size JPEGs. Video uploads use the measured MP4 display size. If that size is unavailable at the start of an X transfer, Telegram upload waits for final inspection. An ambiguous display transform suppresses automatic dimensions and the cover. Mismatched covers are skipped. X video uploads include the known duration for each video, including album entries. A leading movie header has up to 150 ms to arrive before streaming starts. Full validation still gates the final bytes. |
| [Delivery](../src/telegram/mod.rs) and [client](../src/telegram/client.rs) | Admission, extraction, preparation and upload are diagnostic stages. A streaming attempt owns the matching buffer, request and tail release. Replace them together on retry. Hold the last 4 KiB until validation. Only the active attempt may accept a `PendingReply`. Discarding an early rejection from a failed transfer leaves its replacement eligible. Confirm only an unambiguous success after commitment. Stop an album on the first failed batch. Acknowledged earlier batches make later failure partial. |
| [Telegram connections](../src/telegram/client.rs) | Select a shard, initialize its client lazily, track use and release it on drop. The optional warmer uses idle capacity and stops on shutdown. The response is bounded before interpreting the acknowledgement. |

## Verification and release

[CI](../.github/workflows/ci.yml) runs the offline Rust suite, a static deployment settings check and separate Docker and Railpack builds. Both build paths refresh the application crate roots before compiling against cached dependencies. The [image check](../.github/check-image.sh) runs with networking disabled, expects the missing-key validation error and verifies the embedded OpenAPI document against the checkout. [Publishing](../.github/workflows/publish.yml) calls the same verification for its commit. Only the gated publish job receives package-write permission. PostgreSQL tests are explicitly ignored in the default suite and refuse GitHub Actions.

| Change | Fastest useful check |
| --- | --- |
| Requests, redaction, status, wire fixtures | `cargo test --locked --lib api::` and `cargo test --locked --lib operation::` |
| Upstream routing, cache, parser or scheduler | Run `cargo test --locked --lib` with `platform::`, `cache::`, `identity::`, `instagram::` or `x::` |
| Cancellation, fragmentation or delivery | Run the same command with `download::`, `spool::`, `media::` or `telegram::` |
| Stored state, ownership and process restart | [Disposable local database](../CONTRIBUTING.md#test-with-postgresql) and `make test-db` |
| Full local verification | `make check` and `deploy/dokploy/swarm-settings-test.sh`. Use `make bench` for CPU and buffer work or `make bench-http` for [loopback delivery](../benches/support/http.rs). |

When adding a transition, identify its owner, the last point where cancellation is safe, the irreversible effect and the cleanup path. Add a test for an interrupted transition and a test for a late event. Keep the [public traces](fixtures) and this map aligned with the domain code.
