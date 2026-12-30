# Android Native Loading, Packing, and Crash Gates

## 1. Layer Separation First
- Separate Java/Kotlin business code (manifest, components, network stack, JNI call sites) from Native `.so` protection/crypto layers before choosing static vs. dynamic tooling.
- In Native analysis, inspect loading and execution lifecycle BEFORE reading business functions.

## 2. Ordered Native Gates
1. **Load chain**: `.init` / `.init_array` constructors -> `JNI_OnLoad` / `RegisterNatives` -> `dlopen` / `android_dlopen_ext` -> anonymous RX / `memfd` / runtime-rebuilt regions.
2. **Packing / Self-decryption check**: Check if the on-disk `.so` is encrypted, packed, or unpacked at runtime. If packed, DO NOT draw conclusions from the on-disk binary; dump and fix the runtime executable segments first and verify section alignment.
3. **Anonymous execution check**: Inspect `mmap`/`mprotect(PROT_EXEC)`, `memfd_create`, anonymous `rwx`/`r-x`, and suspicious `[anon:.bss]` segments in `/proc/<pid>/maps`. Treat dumped runtime bytes as source of truth when core logic runs anonymously.
4. **Crash / Termination triage**: On `SIGKILL`, `SIGSEGV`, `SIGTRAP`, `BRK`, `abort`, `exit`, or low-address jump, capture syscall trace plus `pc`/`lr`/`sp`, thread id, and `maps` module ownership BEFORE writing any patch.
5. **Function bounds & integrity**: Verify function start/end boundaries before decompiling; check CRC/integrity routines over target `.so`, system libraries, and linker.
6. **Obfuscation**: Identify OLLVM/CFF dispatchers, indirect branches, and bogus control flow; simplify before semantic claims.

## 3. Patch Ownership & Circuit Breaker
- Patch where the check actually lives (target `.so` or dumped image)—never patch system libraries as a lazy workaround.
- Every patch must include evidence (`E1`/`E3`), exact offset/version, and a tested rollback path.
- After 3 consecutive dynamic failures on the same `.so`/chain, stop layering hooks and return to static analysis (`reverse(action="record_attempt", ...)` enforces this).
- If attach/spawn is killed quickly, evaluate a more stable injection path; record the behavioral difference and a rollback before changing approach.
