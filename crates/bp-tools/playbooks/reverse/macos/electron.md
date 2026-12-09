# Electron Asar Unpacking, IPC, and Network Layer

## 1. Safe Unpacking
- Unpack `Contents/Resources/app.asar` (and inspect sibling `app.asar.unpacked/` for native `.node` addons or helper binaries) into a git-ignored workspace or temp directory.
- Check `package.json` entry (`main`), Electron version, preload scripts, and whether JavaScript bytecode (`bytenode` / `.jsc`) or native addons are present.

## 2. Main Process & IPC Surface
- Read main-process modules for `ipcMain.handle` / `ipcMain.on`, window creation (`webPreferences`: `preload`, `contextIsolation`, `nodeIntegration`, `webSecurity`), child process spawning, auto-updater feeds, and local proxy/auth servers.
- Inspect preload scripts (`contextBridge.exposeInMainWorld`) to map the exact renderer-to-main contract.

## 3. Renderer & Protocol Layer
- Locate API base URL tables, HTTP client interceptors, custom request headers, request signing/encryption wrappers, and WebSocket framing.
- Map server topology separately: business API, WebSocket, update server, static CDN, telemetry.
- Validate read-only/unauthenticated handshake endpoints first; keep authenticated tests strictly inside locally authorized environments and never commit credentials.
