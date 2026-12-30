# macOS Native and Hybrid App Protocol Mapping and Replay

Use this after `macos/form-triage` classifies the target as a native AppKit/SwiftUI app or a
hybrid shell (Tauri and similar). Electron goes to `macos/electron` instead.

## 1. Static Mapping

- Recover Swift/ObjC metadata, protocol conformances and string tables. Locate base URLs,
  WebSocket endpoints, update feeds (Sparkle/Squirrel), auth calls, crypto/keychain access
  and serialization code.
- For a hybrid shell, inspect embedded web assets, the Tauri configuration and the IPC
  command handlers; treat the IPC surface as the renderer-to-native contract.
- Do not expect automated decompilers to reconstruct SwiftUI view trees. Focus on
  networking, serialization, auth and update boundaries.
- Pause for user review when interactive GUI decompilation of the main binary is needed.

## 2. Runtime Confirmation

- Trace the exact UI/business trigger before writing broad hooks. Hook the smallest
  URLSession / NSURLProtocol / WebSocket / crypto / keychain method that observes wire
  inputs; capture arguments and returns as `E1` evidence.
- One hypothesis per run; record attempts with `reverse(action="record_attempt", ...)`.
  Three consecutive failures on the same chain trip the breaker.
- Check code signing and runtime injection constraints before blaming the app; record the
  environment and tool versions in the gate.

## 3. Protocol and Replay

- Map server topology separately: business API, WebSocket, update server, static CDN,
  telemetry, support. For each, record headers, body encoding, signature inputs and crypto
  call sites.
- Distinguish build-time constants (public keys, salts, fixed IDs) from runtime session
  secrets (keychain items, refresh tokens, per-request signatures).
- Rebuild the protocol in standalone Python outside the app; when a native helper symbol is
  missing, build the smallest explicit stub and label the boundary in `ANALYSIS.md`.
- Never write real keychain values, refresh tokens, device identifiers or live session
  cookies into docs or committed scripts.

## 4. Verification and Archive

- Read-only/idempotent endpoints: replay fixed inputs 2–3 times plus one corrupted-signature
  counterexample.
- Login or side-effect endpoints: verify signature parity offline first, then run one
  explicitly authorized check.
- Classify every response explicitly (`network_unreachable`, `empty_http`, `param_error`,
  `signature_error`, `auth_error`, `business_error`, `server_error`, `ok`).
- Archive `macos/<name>/ANALYSIS.md`, scripts, evidence and the exact bundle version/build;
  keep captures and credentials out of the repository.
