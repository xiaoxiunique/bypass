# Android Device, Tool Version, and Metadata Contract

## 1. Environment & Version Lock
Before running any dynamic instrumentation, probe and record in the Startup Gate:
- Device model, Android OS version, ABI (`arm64-v8a` / `armeabi-v7a`), root/SELinux state.
- Target package name, `versionName`, `versionCode`, APK split/ABI layout.
- Exact host client and on-device server versions (e.g., instrumentation client vs. server).

## 2. Strict Non-Mutation Rules
- **Version mismatch**: Report the mismatch as a blocker and let the user decide—never silently upgrade, downgrade, or overwrite on-device daemons/libraries.
- **Spawn/attach anomalies**: Check screen lock/wake state, app foreground state, and running processes before blaming scripts or versions.
- **System changes**: Any flashing, system partition edits, system-process injection, or custom ROM hooks require explicit user confirmation first.

## 3. Proxy & Network Hygiene
- Check existing global HTTP proxy settings and host proxy listeners before capture; clean up proxy settings and temporary CA configs immediately after capture.
- Note that switching egress IP or proxy routing can trigger server-side risk checks—distinguish IP risk responses from signature errors.
- Use `bash` `run_in_background` + `until_output` / `keep_alive` for persistent tunnels/proxies (`adb forward`, local proxy) instead of `sleep` polling.
