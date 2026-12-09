# iOS Binary Inspection and Runtime Trigger Path

## 1. Intake & Environment Pairing
- Read prior `ANALYSIS.md`, replay scripts, and device notes first.
- Record device model, iOS version, jailbreak type (rootful/rootless), bundle ID, app version/build, and matching host/device tool versions.

## 2. Binary Acquisition & Static Recon
- Obtain decrypted Mach-O binary (decrypted IPA, on-device decrypted pull, or authorized archive); verify encryption info (`cryptid == 0`) before trusting disassembly.
- Inspect Objective-C classes/selectors (`class-dump` / Mach-O ObjC sections), Swift type metadata, strings, URL schemes, `Info.plist`, network frameworks, and Keychain access points.
- If deep GUI decompilation of the main Mach-O is required, pause and coordinate with the user.

## 3. Runtime Trigger Tracing
- Confirm the exact UI/business trigger path in runtime before writing broad hooks.
- Hook minimal target methods to capture concrete arguments, return values, and call stacks (`E1` evidence).
- Keep hook scripts scoped to one hypothesis per run; log consecutive dynamic failures with `reverse(action="record_attempt", ...)`.
