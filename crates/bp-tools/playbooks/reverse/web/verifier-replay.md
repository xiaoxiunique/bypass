# Offline Protocol Replay and Verification

## 1. Standalone Replay Design
- Implement the replay client outside the browser (Python preferred for HTTP/retry/pagination/parsing).
- If a complex client-side signer/decoder cannot be ported cleanly yet, isolate the smallest headless JS/WASM helper with zero dependency on `window`, `document`, browser profiles, or GUI automation.

## 2. Verification Matrix
1. **Read-only / Idempotent / Offline algorithm checks**: Run the fixed input 2–3 times to confirm deterministic output and stable signatures.
2. **Side-effect or risk-sensitive endpoints** (login, SMS, posting, checkout): Do NOT blindly repeat 2–3 times. Verify parameter/signature parity offline first, then run a single explicitly authorized test (or read-only dry-run equivalent).
3. **Boundary & Pagination**: Verify first page, cursor/next page, empty result, invalid parameter, timeout, and redirect handling.
4. **Counterexample Check**: Intentionally corrupt one signed field or timestamp and confirm the server rejects it—proves the signature is actually being checked and success was not accidental.

## 3. Error Taxonomy
Classify every failure explicitly instead of retrying blindly:
- `network_unreachable` · `tls_handshake` · `empty_http` · `param_error` · `signature_or_crypto_error` · `auth_or_permission` · `business_error` · `server_error` · `ok`.

Never treat HTTP 200 alone as business success; inspect business status codes and payload schema.
