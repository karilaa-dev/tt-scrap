# Importing Instagram accounts

The HTTP account-import administration endpoints (`/v1/instagram/accounts`, `/v1/instagram/accounts/imports`, and `/v1/instagram/device-profiles`) were removed from the streamlined public API.

To provision Instagram accounts for the Android app backend, mount a private session manifest or session directory at startup as described in [Instagram setup](instagram-app.md). Existing sessions and health state continue to persist in PostgreSQL.
