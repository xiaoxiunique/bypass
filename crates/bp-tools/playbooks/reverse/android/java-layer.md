# Android App Layer: Manifest, Components, and Network Stack

Use this after `android/metadata-contract` when the gate is in Java/Kotlin code, before
reaching for `android/native-gates`. If the protection turns out to be native, stop here and
switch playbooks rather than drawing conclusions from the Java layer.

## 1. Manifest and Surface

- Read `AndroidManifest.xml`: package, `versionName` / `versionCode`, `minSdk` /
  `targetSdk`, `android:debuggable`, `usesCleartextTraffic`, network security config.
- Enumerate activities, services, receivers and providers; mark exported components,
  intent filters, deep links and permissions. These are the entry points a runtime probe
  may need.
- Inspect APK splits and ABI layout; keep the original APK and the decoded tree under a
  git-ignored workspace, recording hashes.

## 2. Decompile and Locate the Wire Path

- Decode resources and Java/Kotlin with `apktool` / `jadx` (or equivalent). Prefer readable
  decompilation over bytecode when tracing control flow.
- Find the network stack: OkHttp/Retrofit clients and interceptors, base-URL tables,
  custom headers, cookie jars, request signing/encryption wrappers, protobuf/GraphQL
  codecs, WebSocket clients.
- Trace from the actual call site to the final interceptor that mutates the request. Record
  class/method names and content hashes so future builds can be diffed.
- Locate the JNI boundary: `System.loadLibrary`, `native` method declarations, and the
  Java call sites that hand data to native code. That boundary usually marks the handoff to
  `android/native-gates`.

## 3. Dynamic Confirmation

- Hook the smallest Java/Kotlin method or interceptor that observes the wire inputs
  (arguments, headers, signature inputs) and log concrete values as `E1` evidence.
- Keep one hypothesis per run. Call `reverse(action="record_attempt", ...)`; three
  consecutive failures on the same chain trip the breaker.
- Check foreground/lock state before blaming a hook. If attach/spawn is killed quickly,
  record the behavior and evaluate a more stable injection path instead of layering hooks.

## 4. Boundaries and Redaction

- If the deciding logic is in a native library, anonymous RX segment or runtime-rebuilt
  image, switch to `android/native-gates`; do not claim the Java layer is the canonical
  mutation point.
- Never paste live tokens, cookies, device identifiers or signing keys into
  `ANALYSIS.md` or committed scripts; document structure, lengths and placeholders only.
