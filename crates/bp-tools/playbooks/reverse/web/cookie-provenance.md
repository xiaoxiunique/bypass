# Cookie, Token, and Dynamic State Provenance

## 1. Build a State Provenance Table
For every required cookie, header, and dynamic parameter, trace:
1. **Producer**: `Set-Cookie` header, bootstrap API response, inline HTML/window JSON, local/session storage, or client-side JS/WASM computation.
2. **Consumer**: Which endpoints validate it and whether it is bound to path, query, body, timestamp, or IP/UA.
3. **Lifetime & Rotation**: Fixed per build, per session, per request, or time-windowed.
4. **Offline Rebuildability**: Reproducible in pure HTTP/Python, requires minimal JS/WASM helper, or requires user-authenticated session state.

## 2. Find the Canonical Mutation Point
- Trace backwards from the actual wire call (`fetch`, `XMLHttpRequest.prototype.send`, WebSocket `send`, worker `postMessage`) via initiator call stacks.
- Locate the single final interceptor or encoder where the signature/payload is finalized right before dispatch—avoid analyzing dead wrapper layers.
- Record script URL/filename and content hash so future drift can distinguish normal rotation from protocol changes.

## 3. Redaction Discipline
- Never paste raw session cookies, bearer tokens, device IDs, or private user identifiers into `ANALYSIS.md` or source files.
- Document only token structure (length, prefix, base64/JWT claims schema) and use placeholders (`<SESSION_COOKIE>`, `<SIGN_HEADER>`).
