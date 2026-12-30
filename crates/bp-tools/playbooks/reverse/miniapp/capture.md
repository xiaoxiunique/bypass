# Desktop WeChat Miniapp Traffic Capture (Clash + mitmproxy)

Use this when a miniapp must be observed at runtime on macOS desktop WeChat. Package
extraction and backend-boundary classification are covered by `miniapp/extract`; this
playbook ends at a usable capture file (HTTP/2 + WebSocket), not at token or send semantics.

## 1. Identify the exact process path

The miniapp does not run inside the main WeChat process. It runs in `WeChatAppEx` /
`WeChatAppEx Helper`. Several WeChat installations can coexist and their helpers share the
same name, so never match by process name alone.

```sh
ps -axo pid=,ppid=,comm=,args= | rg 'WeChatAppEx|WeApp'
```

Prefer the exact path reported by the proxy for a live connection
(`metadata.processPath` in Clash `/connections`). Route with `PROCESS-PATH`, not
`PROCESS-NAME`.

## 2. Start mitmproxy

```sh
mitmdump --listen-host 127.0.0.1 --listen-port 8081 \
  --set confdir="$HOME/.mitmproxy" \
  -w <capture>.flows -v
```

- The proxy CA must be trusted by the miniapp container. If installation is required,
  install it in the login and System keychains as appropriate.
- Success signal: requests appear as `GET/POST ... HTTP/2.0`. If only CONNECT/TCP lines
  appear, the tunnel was not decrypted (CA, pinning, or filtering).
- `-v` prints request lines, query strings and headers, which can include session
  credentials. If you redirect it to a file, treat that file as a credential: mode `0600`,
  delete it when done.
- WebSocket payloads are not printed by `-v` (only "WebSocket text message"). Read frame
  bodies from the flow's `websocket.messages` or from an addon.

## 3. Route only the target process through the proxy

Add a proxy endpoint for the local listener and a process rule before `MATCH`, `DIRECT`
and all domain rules. Keep the rule as narrow as possible. If Clash/mihomo is unavailable,
use mitmproxy `transparent` mode with pf redirection (root; coarse) or a per-app proxy;
process selection and narrowing stay the same.

```yaml
# proxy enhancement
prepend:
  - name: bp-mitm
    type: http
    server: 127.0.0.1
    port: 8081

# rule enhancement (must precede MATCH/DIRECT/domain rules)
prepend:
  - 'PROCESS-PATH,<exact process path>,bp-mitm'
```

- Long-lived setup: persistent proxy-profile enhancements are fine.
- One-off capture: back up the active configuration before editing and keep the backup
  until cleanup is verified. Prefer a temporary rule and restore the original
  configuration immediately afterwards. Applying a profile or hot-reloading rebuilds the
  tunnel and can briefly drop connectivity (TUN/DNS); say so before doing it.

Temporary reload without persisting the profile:

```sh
jq -Rs '{payload: .}' <modified-config>.yaml > /tmp/reload.json
curl -X PUT --unix-socket <clash-socket> 'http://localhost/configs?force=true' \
  -H 'content-type: application/json' -d @/tmp/reload.json
```

- Verify the first rule and that the target process actually uses the new chain:

```sh
curl -s --unix-socket <clash-socket> http://localhost/rules | jq -r '.rules[0]'
curl -s --unix-socket <clash-socket> http://localhost/connections \
  | jq -r '.connections[] | select((.metadata.process // "")|test("WeChatAppEx")) | [.metadata.host,(.chains|join(">"))] | @tsv'
```

## 4. Old connections do not migrate

Connections opened before the rule keep their old chain. Either restart the miniapp or
delete only the target process's connections (`DELETE /connections/<id>` after filtering
by `metadata.process`). Do not flush unrelated connections.

## 5. Narrow the capture to one miniapp

The process path can cover preloaded or other miniapps sharing the same network service.
Add at least one narrowing condition:

- `Referer: https://servicewechat.com/<appid>/...`
- an `appId` / `mini_app_id` parameter in the URL or query
- the target's business domain (`servicewechat.com` is shared and is not enough)

Use an addon allow-list for these fields, or an `allow_hosts` whitelist. Under TUN fake-IP
(`198.18.x.x`), never use negative `ignore_hosts` patterns: they also match the fake IP and
turn the target into a blind TCP tunnel. Prefer full decryption plus filtering.

## 6. Verify the capture is complete

- Business requests are present as decrypted HTTP/2 flows.
- `101 Switching Protocols` upgrades appear as WebSocket flows; inspect
  `websocket.messages` in both directions.
- The capture contains the action you intended to observe, not just page loads or
  preflight requests.

## 7. Classify failures instead of retrying

- CONNECT/TCP only: CA not trusted, pinning, or the rule/filter did not match.
- TLS handshake failure: likely pinning on that host; record it and stop retrying.
- Empty reply or immediate close: check upstream reachability and client reconnect state.
- Traffic from another WeChat instance: wrong `PROCESS-PATH`.

## 8. Cleanup and credentials

- Restore the original Clash rule order and proxy-group selection; confirm the first rule
  is no longer the capture proxy.
- Stop mitmproxy and confirm the listener is closed (`nc -z 127.0.0.1 8081` fails).
- Keep flows and `-v` logs at `0600`; delete temporary profiles, scripts and logs that are
  no longer needed. Both file types can reconstruct cookies and tokens.
- Record `appId`, version, exact process path and capture path in `ANALYSIS.md`.
- Never paste real tokens, cookies, device identifiers or signatures into documentation;
  use placeholders, lengths or hashes.

## 9. Out of scope

Token lifetime, login-state renewal, RPC replay and message-send semantics are
account/business behavior. Keep them in a separate private note; do not fold them into the
capture procedure.
