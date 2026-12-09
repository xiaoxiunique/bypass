# Web Startup and Traffic Triage

## 1. Separate Shell, Telemetry, and Business Wire Traffic
- Inspect actual network requests first—never rely solely on static source guesses.
- Filter out static assets, analytics beacons, and third-party trackers to isolate the canonical business API endpoints (HTTP/JSON, GraphQL, WebSocket, protobuf, gRPC-Web).
- Capture exact wire artifacts: method, URL, query params, headers (including ordering/casing), body encoding, HTTP version, and status + business payload.

## 2. Classify the Protection Gates
For each target endpoint, label which gates actually block a plain HTTP replay:
- **Session gate**: cookies, CSRF tokens, bearer/JWT headers, origin/referer checks.
- **Signature gate**: request HMAC, custom digest headers, nonce + timestamp pairs, body hashes.
- **Challenge / Bootstrap gate**: initial config fetch, JS/WASM challenge, proof-of-work, anti-bot cookies.
- **Codec gate**: compressed, protobuf, encrypted request/response envelopes, custom fonts/obfuscated text.
- **Transport gate**: TLS/JA3/ALPN, HTTP/2 frame behavior, strict User-Agent consistency.

## 3. Minimal Read-Only Verification Probe
- Before reading minified bundles, replay a single read-only request with stripped headers to learn which headers/cookies are truly enforced vs. decorative noise.
- Record each confirmed gate as `E1` evidence with the exact differential response.
