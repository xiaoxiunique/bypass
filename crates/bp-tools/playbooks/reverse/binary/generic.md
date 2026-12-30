# Generic Binary and Script Intake, Mapping, and Patch Delivery

Use this when the target is a standalone binary, a script bundle or a mixed artifact that
does not fit the Web, Android, iOS or macOS app playbooks. Keep the same gate, evidence and
circuit-breaker rules as every other path.

## 1. Inventory Before Interpretation

- Identify file type, architecture, ABI, endianness, entry point, sections/segments,
  imports/exports, symbols, embedded strings, configs and resources.
- Record hashes and versions for the target and every helper library used to inspect it.
- Separate the original artifact from decoded/dumped/extracted copies; never analyze a
  mutated copy as if it were the original.

## 2. Locate the Decision Path

- Map initialization and the path to the feature under study: loader/entry, config parse,
  network client, crypto/auth, update channel, plugin loading, IPC.
- Cross-reference strings, imports and call sites; mark which findings are static (`E3`)
  and which still need runtime confirmation.
- Prefer a small, reproducible probe over broad instrumentation. One variable per run.

## 3. Dynamic Verification

- Feed the smallest valid input; observe arguments, return values, syscalls or wire bytes.
- Hook or patch only where the decision actually happens; every patch needs evidence,
  exact offset/version and a tested rollback.
- Record attempts with `reverse(action="record_attempt", ...)`; three consecutive failures
  on the same chain trip the breaker and send you back to static analysis.

## 4. Cross-Check and Delivery

- Resolve conflicts between static and runtime evidence in favor of runtime observation,
  then re-check the static model that predicted it.
- Deliver reproducible scripts, patch files, offset/version notes and a rollback command;
  do not deliver a one-off interactive session as the result.
- Redact credentials, keys, device identifiers and private paths from notes and scripts;
  keep raw captures and secrets in a git-ignored location.
