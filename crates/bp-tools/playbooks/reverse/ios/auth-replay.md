# iOS Authentication Separation and Offline Replay

## 1. Separate Static vs. Session Secrets
- Clearly distinguish build-time constants/public keys/salts from runtime session tokens, Keychain secrets, and per-request signatures.
- Map exact wire inputs: HTTP headers, request body serialization, signature fields, and encryption call sites.
- Never write real Keychain values, refresh tokens, device UDIDs, or live session cookies into docs or committed scripts.

## 2. Offline Replay & Minimal Stubs
- Rebuild the protocol in standalone Python outside the device.
- When an isolated native helper symbol is missing, construct the smallest explicit stub and label its boundary clearly in `ANALYSIS.md`.

## 3. Structured Verification
- For read-only/idempotent endpoints, replay fixed inputs 2–3 times plus one corrupted-signature counterexample.
- For login or side-effect endpoints, verify signature generation offline first and only execute a single authorized check.
- Classify every response explicitly (`network_unreachable`, `empty_http`, `param_error`, `signature_error`, `auth_error`, `business_error`, `server_error`, `ok`).
