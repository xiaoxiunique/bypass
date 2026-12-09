# Miniapp Package Extraction and Backend Boundary Check

## 1. Package Acquisition & Intake
- Pull packages from an authorized desktop container or test device; record exact source path, `appId`, version, and main/subpackage layout.
- Keep original packages and unpacked outputs in git-ignored paths (`captures/` or `artifacts/`) and record only paths + hashes in `ANALYSIS.md`.

## 2. Static Structure & Request Mapping
- Inspect `app.json` / `app-config.json` for page routes, subpackages, network domain allowlists, and plugins.
- Trace `app-service` / request wrapper modules to map API endpoints, custom headers, request signing, and login/code-exchange flows.

## 3. Classify Backend Boundaries Honestly
Separate endpoints into four categories:
1. **Unauthenticated HTTP API** (directly replayable).
2. **Session/Token-authenticated HTTP API** (replayable with authorized local session).
3. **Signed / Encrypted HTTP API** (map canonical signer and verify offline).
4. **Platform-hosted Cloud Functions / WebView hybrid**: If an endpoint executes exclusively inside a platform-managed cloud-function channel unreachable externally, document that boundary explicitly—never claim external replay where none is possible.

Keep real tokens/codes out of documentation; document formats and placeholders only.
