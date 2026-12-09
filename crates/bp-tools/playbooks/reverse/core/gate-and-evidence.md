# Startup Gate, Evidence Grading, and Circuit Breaker

## 1. Two-Step Startup Gate
1. **Step 0 (Read-Only Probe)**: Read existing `README.md`, `ANALYSIS.md`, and workspace index (if present). Gather tool versions, target binary/bundle metadata, or device status via read-only commands.
2. **Step 1 (Lock Gate)**: Call `reverse(action="set_gate", ...)` with observed values. Put `"unknown"` for any genuinely unobservable item—never invent versions, scopes, or architectures.
3. If scope or authorization is unclear, stop and ask before advancing to `recon`.

## 2. Evidence Hierarchy (Never Overwrite Higher With Lower)
- **E1 (Runtime observation)**: Captured wire payloads, hook return values, syscall traces, device logs.
- **E2 (Offline reproduction)**: Standalone replay scripts succeeding outside the target app/browser, deterministic test vectors, reproducible patches.
- **E3 (Static analysis)**: Disassembly, decompiled code, symbols, strings, manifests, configs.
- **E4 (Heuristic)**: Naming inference, pattern similarity, unverified hypothesis.

Always record observations with `reverse(action="add_evidence", ...)`. When new runtime facts disprove an earlier note, call `reverse(action="supersede_evidence", status="contradicted"|"superseded", ...)`—never erase history.

## 3. Dynamic 3-Strike Circuit Breaker
- Call `reverse(action="record_attempt", chain="<target/symbol>", result="ok"|"fail")` after each dynamic probe/hook/patch test.
- Three consecutive failures on the same chain trip the breaker automatically. Stop layering dynamic patches; return to static analysis (call graph, maps, syscall/pc/lr) and only unlock via `reset_attempt` once new static evidence explains the failure.

## 4. Phase Progression & Compaction Safety
- Advance strictly in order (`intake -> recon -> map -> rebuild -> verify -> package -> review`). Moving backward requires a written `reason`.
- State persists to `.bp/reverse/state.json` and re-injects a compact summary on every request tail so compactions never wipe gate fields, evidence, or tripped chains.
