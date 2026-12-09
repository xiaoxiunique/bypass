# macOS Bundle Form Triage and Binary Classification

## 1. Bundle Metadata First
Inspect the `.app` or mounted `.dmg` using read-only tools before deep analysis:
- `Contents/Info.plist` (bundle ID, short version, build number, URL schemes, ATS/entitlements).
- Code signature and entitlements (`codesign -dv --entitlements -`), Mach-O architectures (`lipo -info` / `file`), and bundle size breakdown.

## 2. Architecture Triage
Classify the application shape immediately to pick the right workflow:
- **`Contents/Resources/app.asar` present** -> Electron app (load `macos/electron`).
- **Swift/ObjC frameworks under `Contents/Frameworks/` & `Contents/MacOS/`** -> Native AppKit/SwiftUI app.
- **Single large Mach-O + embedded web assets / WKWebView** -> Tauri or hybrid shell.
- **`Sparkle.framework` / CrashReporter / Squirrel** -> Document update feed URLs and signature verification channels.

## 3. Native Binary Strategy
- Recover Swift/ObjC metadata, protocol conformances, and string tables to locate API base URLs, WebSocket endpoints, update channels, and crypto calls.
- Do not expect automated decompilers to cleanly reconstruct SwiftUI view trees; focus on networking, serialization, and auth boundaries.
- Pause for user review whenever interactive GUI decompilation is needed.
