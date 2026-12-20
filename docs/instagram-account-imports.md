# Importing Instagram accounts

> [!NOTE]
> The HTTP account-import administration endpoints (`/v1/instagram/accounts`, `/v1/instagram/accounts/imports`, `/v1/instagram/device-profiles`) were removed from the streamlined public API. Provision Instagram accounts via private session manifests or directories as described in [Instagram setup](instagram-app.md).

Use `POST /v1/instagram/accounts/imports` to import a browser cookie export, login credentials, or both. The same endpoint updates saved accounts.

## 1. Prepare the service

Configure the [app backend](instagram-app.md), database, proxies and API key. Use HTTPS for a remote service. An empty account pool can return 503 on readiness while the administration API is available.

Set the API origin in your shell and make the existing service API key available as `TT_SCRAP_API_KEY`:

```sh
export TT_SCRAP_BASE_URL='http://127.0.0.1:8000'

curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/accounts" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY"
```

## 2. Prepare a CSV, JSON or cookie export file

Keep files private, for example with `chmod 600 /private/instagram-accounts.csv`. Session cookies grant account access. Treat the database and its backups as credential storage.

### CSV

| CSV column | Meaning |
| --- | --- |
| `User ID / Email Address` | Instagram login username or email; use the listed username when updating a known account |
| `Password` | Account password, preserved exactly |
| `First Secret Question` | Authenticator **TOTP secret**, not a security question or a current six-digit code |
| `Device Profile` | Optional device profile ID; blank or `random` selects one automatically |
| `Cookies` | Optional JSON cookie array; use CSV quoting for embedded quotes |

```csv
User ID / Email Address,Password,First Secret Question,Device Profile
'example_account,REPLACE_WITH_PASSWORD,REPLACE_WITH_BASE32_SECRET,galaxy-s23-android-14
```

Leave the TOTP field blank for accounts without authenticator 2FA. Keep passwords exact and use CSV quoting for embedded quotes, commas or newlines. For authenticator accounts, use the seed or a supported TOTP URI and keep the server clock synchronized.

### JSON

Save this structure to a private file, such as `/private/instagram-accounts.json`:

```json
{
  "accounts": [
    {
      "username": "example_account",
      "password": "REPLACE_WITH_PASSWORD",
      "totp_secret": "REPLACE_WITH_BASE32_SECRET",
      "device_profile": "galaxy-s23-android-14"
    }
  ]
}
```

Discover supported profiles with:

```sh
curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/device-profiles" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY"
```

### Browser cookies

Keep the original cookie domain, path and expiration. Upload one JSON array per account, one per line, or one pretty-printed array. For a combined import, put the cookie array in the JSON account’s `cookies` field alongside the complete login backup.

```sh
curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/accounts/imports" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY" \
  -H 'Content-Type: text/plain' \
  --data-binary @/private/instagram-cookies.txt
```

## 3. Submit the import

CSV multipart upload:

```sh
curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/accounts/imports" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY" \
  -F 'file=@/private/instagram-accounts.csv;type=text/csv'
```

JSON upload:

```sh
curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/accounts/imports" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @/private/instagram-accounts.json
```

A raw CSV upload uses `Content-Type: text/csv` with `--data-binary @/private/instagram-accounts.csv`. Send up to 100 accounts in a request of at most 1 MiB. Allow time for each row or submit smaller batches.

## 4. Update an existing account

### Add or replace cookies

Upload the replacement cookie export using the same text upload shown above. Omit login fields to preserve the saved password backup. Supply complete credentials in this request if an expired export needs password fallback. Successful verification can reactivate a dead account.

### Add or replace password and 2FA

Use the username from the account list and send the JSON or CSV login fields. Include the TOTP seed every time you replace a backup for an authenticator account. Omitting it clears the saved seed. A login-only update to a known username confirms storage and leaves its current session and dead status intact.

## 5. Read the per-account results

An HTTP 200 response can contain failures. Inspect every result; `curl --fail-with-body` only detects HTTP-level errors.

```json
{
  "results": [
    {"row": 1, "account_id": "account-id", "status": "imported"},
    {"row": 2, "account_id": "existing-account-id", "status": "updated"},
    {"row": 3, "status": "failed", "error_code": "upstream_rate_limited"},
    {"row": 4, "status": "skipped", "error_code": "batch_rate_limited"}
  ]
}
```

Each row number counts accounts starting at one. An unchanged account can return `duplicate`. Successful rows commit individually. Check the account list after an interrupted request before resubmitting it.

## 6. Verify persistence and account selection

```sh
curl --fail-with-body "$TT_SCRAP_BASE_URL/v1/instagram/accounts" \
  -H "Authorization: Bearer $TT_SCRAP_API_KEY"
```

The oldest healthy accounts up to `INSTAGRAM_ACTIVE_ACCOUNTS` are active. Additional healthy accounts are reserves. A restriction or unrecoverable session failure can mark an account dead. Inspect the account and resolve challenges through Instagram. A verified replacement session can reactivate it.

Accounts persist across restarts in the same database and schema. Protect credentials and backups against unauthorized access. Old password sessions created before backup support need a login credential update to enable recovery. Older releases cannot load cookie-only accounts.

## Troubleshooting

| Error | Next step |
| --- | --- |
| HTTP 401 | Use the service API key in the bearer header. |
| `invalid_account_import` / HTTP 422 | Check headers/JSON shape, required values, batch size, duplicate usernames, and TOTP secret format. |
| `invalid_device_profile` / HTTP 422 | Select an ID from the device-profile endpoint, or omit it. |
| `import_busy` / HTTP 409 | Wait for the current import to finish. |
| `proxy_check_failed` | Check the configured proxy pool, credentials, and access to the HTTPS IP probe. No account password is submitted on a failed probe. |
| `upstream_rate_limited`, `batch_rate_limited` | Stop immediate retries. Check the account/route state and retry later, after throttling clears. |
| `upstream_server_error` | Instagram's login service returned HTTP 5xx. Retry later; automatic recovery cools down and keeps the account and saved credentials. |
| `challenge_required`, `feedback_required`, `batch_verification_required` | Stop the batch and review the failed account. Resolve the account's challenge through Instagram; the importer cannot complete interactive challenges. |
| `unsupported_two_factor` | Check that authenticator TOTP is available and that the supplied seed belongs to this account. Other verification methods are unsupported. |
| `login_rejected`, `login_session_not_returned` | Check account status and exact login credentials. The server did not obtain a usable bearer session. |
| `session_expired` | Import a fresh cookie export, or include complete login credentials with cookies for password fallback during import. |
| `session_check_failed` / `account_mismatch` | The session could not be verified for the expected account. Check that cookies, username, password and TOTP belong to the same account. No new session or backup was saved for that row. |
| `instagram_database_unavailable` / HTTP 503 | Restore database access, then check the account list for previously committed rows before retrying. |

Legacy fallback covers media extraction. For upstream attempt counts and SQL, see [legacy-provider measurements](instagram-app.md#measuring-legacy-provider-use).

For tt-bot version `613f6d3`, deploy a tt-scrap version that supplies `method` and `resolved_url` first. The older tt-scrap revision `66e8cbf` omits these fields.
