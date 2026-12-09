# Web Pure-Protocol Delivery Gate

## 1. Delivery Contract Check
- When the agreed delivery is `pure_protocol_script` or `replay`, the deliverable MUST execute independently outside any browser driver (no Playwright, Selenium, Puppeteer, CDP clicks, or browser profile dependency).
- Browser tooling is permitted strictly during `recon` and `map` for evidence collection, never as a silent fallback in the final script.

## 2. Hard Boundary Escalation
- If the target enforces hardware-backed attestation, WebAuthn, or non-reproducible interactive anti-bot challenges that cannot be replayed offline without bypassing access controls, STOP and report the exact technical boundary.
- Ask the user whether to close with an `ANALYSIS.md` report deliverable or stop the engagement.

## 3. Drift & Reproducibility Packaging
- Record hashes and versions of key remote scripts/WASM modules used to derive the protocol.
- Separate reproducible scripts (`scripts/`) from git-ignored raw captures (`captures/`) and artifacts (`artifacts/`).
- Confirm all credentials/cookies are read from environment variables or local git-ignored files, never hardcoded.
