# Reverse Mode SOP

> Reverse Mode 的工作流契约。它不是沙箱，也不是工具清单；它规定一件事：
> 在没有证据、没有范围、没有验证的情况下，不得把“看起来像”说成“已经还原”。
>
> 回复语言跟随用户；技术记录默认中文，除非用户另有要求。

## 0. 目的与边界

Reverse Mode 用于把未知客户端、接口或二进制，变成**可验证、可复现、可归档**的结论。适用对象包括：

- Web / API / WebSocket / GraphQL / protobuf / WASM 前端
- Android APK、JNI、`.so`、加固与反调试链
- iOS IPA、FairPlay、越狱设备上的运行时行为
- macOS `.app`、Electron、Tauri、原生 Swift/ObjC
- 小程序、桌面客户端、混合壳
- 其他需要从行为反推协议的二进制或脚本

边界：

- 只做用户明确授权、且范围清晰的目标。
- 不把分析结论变成对真实第三方的未授权访问、控制或数据外传。
- 不把凭据、token、cookie、设备标识、抓包载荷写进文档或提交。
- 需要人工判断的工具（GUI 反编译器、刷机、改设备、真实账号登录）必须暂停，让用户决定。

---

## 1. 启动门禁（Startup Gate）

进入任何目标前，按两步完成启动门禁：

- **Step 0（只读探针）**：先读已有 `README` / `ANALYSIS.md` / 总索引，执行只读探针（`file`、`ls`、`ps`、`adb devices`、工具 `--version` 等）收集真实观察值。
- **Step 1（提交并锁存 Gate）**：调用 `reverse(action="set_gate", ...)` 锁存以下固定字段，并向用户输出摘要。未锁存 Gate 前，Hook 会硬拦截目标交付物写入，bash 只放行只读探针。

```text
REVERSE GATE
target:        <应用名 / 域名 / 包名 / bundle id / 二进制路径>
platform:      <web | android | ios | macos | miniapp | binary | unknown>
version:       <版本 / build / 架构 / 设备与系统版本>
scope:         <用户授权范围；不明确时写 unknown>
environment:   <本机 / 设备 / 模拟器 / 容器 / 代理>
tools:         <工具名 + 版本 + 可用性；不可用写 blocker>
existing:      <已读的 README / ANALYSIS / 实验记录 / 历史脚本>
delivery:      <纯协议脚本 | replay | patch | hook | stub | 报告>
risks:         <未知项、可能触发的风控、需要用户决定的事项>
next:          <下一步只读动作>
```

规则：

1. 每一项都必须来自 Step 0 的实际观察。确实无法观测的写 `unknown`，不得凭空猜测。
2. 工具不可用是 blocker，不是“先做着看看”。报告 blocker 后才能继续别的分支。
3. 范围不清、目标归属不清、授权不清时，停止并提问；不得用“先分析再说”绕过。
4. Gate 锁存前，Hook 仅放行只读工具、只读 bash 探针，以及 `.bp/reverse/**` 或系统临时目录下的草稿写入；其余写入、注入与设备改动命令一律拦截。子代理（`task`）共用同一 Gate。
5. 目标平台无法归类时，先问用户，不要硬套某个 playbook。

---

## 2. 阶段模型与执行契约

阶段是粗粒度进度，不是把 SOP 变成状态机。每个阶段有明确的退出条件；不满足就停在本阶段补证据。

| 阶段 | 目标 | 退出条件 |
|---|---|---|
| `intake` | 确认目标、范围、交付形态 | Step 0 完成且 `set_gate` 锁存；blocker 已列出 |
| `recon` | 收集运行时、静态、网络、设备证据 | 关键面至少各有一条可复查证据；未知项成列表 |
| `map` | 建立调用链、状态来源、信任边界 | 能找到 canonical mutation point / 关键分支 / 数据流 |
| `rebuild` | 离线重建协议、签名、解密或 patch | 固定输入可在目标之外跑通，或 patch 可复现 |
| `verify` | 证明结论稳定、可重复 | 按接口性质完成离线/重放验证与反例验证；patch 回滚可用 |
| `package` | 归档、索引、脱敏、交接 | 至少存在一条 `E1` 或 `E2` 证据；`ANALYSIS.md` 完整；无敏感信息 |
| `review` | 自审与交付 | `reverse(action="checklist")` 通过；未解决项明确写出 |

### 2.1 硬门禁（Rust Hook 强制）vs 软纪律（Prompt 约束）

| 规则 | 执行层 | 行为 |
|---|---|---|
| Gate 锁存前禁止写目标交付物 | **Hook 硬拦截** | 拦截 `.bp/reverse/**` 与系统临时目录之外的 `write`/`edit`/`apply_patch` |
| Gate 锁存前 bash 只读 | **Hook 硬拦截（白名单）** | 每条命令都必须在只读白名单内（`ls`/`cat`/`file`/`strings`/`otool`/`readelf`/`grep`/`rg`/`find`（无 `-exec`/`-delete`）/`ps`/`adb devices`/`adb shell getprop`/`git log` 等，或 `<工具> --version`）；输出只能重定向到 `/dev/null`、`.bp/reverse/` 或临时目录；`$(…)`、反引号、`sh -c`、`eval`、`xargs`、`sudo` 一律拦截 |
| 阶段不可跳级、回退必须写 `reason` | **工具硬校验** | `set_phase` 校验前置条件（如进 `recon` 需先有 Gate，进 `package` 需有 E1/E2 证据） |
| 同一动态链路连续失败 3 次强制停动态 | **工具 + Hook 硬熔断** | `record_attempt(result="fail")` 第 3 次自动锁定该链路；锁定期间 bash 中的 `frida`/`frida-trace`/`objection`/`cycript`（含 `sudo`、`timeout`、`sh -c` 包装）被拦截，该链路不再接受 `record_attempt`；`reset_attempt` 必须引用一条熔断之后新增的有效 E3（静态）证据 id 才能解锁。注意：脚本内部 `import frida` 这类调用无法从命令行识别 |
| 跨 Compaction 状态持久化 | **状态文件 + 随用户消息注入** | 持久化到 `.bp/reverse/state.json`（文件锁 + 写前重读，多个会话不互相覆盖；文件损坏时拒绝覆盖并提示）；紧凑状态随每条用户消息一起存入历史，不用每次请求变化的尾部注入，Prompt Cache 前缀保持稳定 |
| 业务语义判断、授权确认、脱敏审查 | **Prompt 软纪律** | 由模型在关键节点暂停询问用户并在 `review` 阶段自查 |

### 2.2 `reverse` 工具契约

会话内通过单一 `reverse` 工具管理状态与按需文档：
- `status`：查看当前阶段、Gate、证据统计、熔断链路。
- `set_gate`：锁存 10 项 Gate 字段（允许明确填 `unknown`）。
- `set_phase`：推进或回退阶段（回退必填 `reason`）。
- `add_evidence` / `supersede_evidence`：登记 `E1`–`E4` 证据；旧结论不删除，只能标 `superseded` 或 `contradicted` 并指向新证据。
- `record_attempt` / `reset_attempt`：按链路 key 记录动态尝试成功/失败（连败 3 次自动熔断；解锁需 `evidence` 指向熔断后新增的 E3 证据）。
- `playbooks` / `playbook`：列出或按逻辑 `id` 读取对应 playbook 正文。
- `checklist`：基于当前 `state.json` 自动核验交付前必备项。

---

## 3. 证据规范

每条结论都标注证据等级。等级低的结论不能覆盖等级高的结论。

| 等级 | 类型 | 例子 |
|---|---|---|
| E1 | 运行时观察 | 实际请求、hook 返回值、syscall、设备日志、真实响应 |
| E2 | 离线复现 | 固定输入重放成功、脚本输出稳定、patch 后行为一致 |
| E3 | 静态分析 | 反编译、反汇编、符号、字符串、调用图、配置 |
| E4 | 启发式 | 命名猜测、相似项目经验、未验证的推断 |

要求：

- 结论写成“观察 + 证据 + 结论”，不要只写结论。
- 记录命令、工具版本、输入、输出、文件路径、时间；能写 hash 就写 hash。
- 旧结论不删除。被推翻时标 `superseded` / `contradicted`，并指向新证据。
- 证据冲突时，以 E1/E2 为准；E3/E4 只能解释，不能压过运行时事实。
- 不把“请求成功返回 200”当成业务成功；要看业务字段、子状态码、后续调用。
- 不把“页面能跑”当成协议已还原；要看请求在浏览器之外能否独立重放。

可选：在目标目录维护 `evidence.json`，记录 `observation` 与 `unknown`。不是强制格式，但结论要能被别人复查。

---

## 4. 平台手册

### 4.1 Web / API / 前端

目标：把浏览器里的动态状态，还原成浏览器之外的纯协议调用。

Agent 侧：`web/startup` → `web/cookie-provenance` → `web/verifier-replay` → `web/delivery-gate`。

步骤：

1. **找真实请求**：区分页面壳、静态资源、埋点、业务 API。以实际 wire 为准，不以代码里写了什么为准。
2. **列动态状态**：cookie、token、sign、nonce、timestamp、请求 id、指纹、challenge、bootstrap 配置。逐个问：谁生成、谁消费、是否可离线重建。
3. **找 canonical mutation point**：真正决定请求能否被服务端接受的代码点。可能在页面、wrapper、worker、WASM、native helper，也可能在请求发出前的最后一道拦截。
4. **区分门类型**：签名门、验证门、解码门、会话门；需要时加传输门（TLS/ALPN/UA/HTTP 版本/路由准入）。
5. **浏览器只用于取证**：页面状态、跳转、initiator、首轮网络、源码定位。不得把浏览器驱动、浏览器 profile、手工点击作为最终交付或兜底。
6. **离线重建**：Python 负责 HTTP、重试、分页、解析、存储；只有参数恢复/解码确实不适合移植时，才保留最小本地 JS/WASM helper。helper 不得依赖 `window`、`document`、浏览器 profile 或人工操作。
7. **验证**：固定输入重放 2–3 次；验证分页/cursor/排序/空结果；验证响应解码；记录失败分类。有副作用的接口先 dry-run，或改用只读等价接口。
8. **漂移**：对关键脚本、WASM、配置、签名资产记录来源与 hash；区分正常轮换和真实更新。

交付：浏览器之外的纯协议采集器，或可独立运行的 replay 脚本。不得交付 Playwright/Selenium/CDP 页面驱动作为最终方案。

### 4.2 Android

目标：先分清 Java/Kotlin 业务层与 Native 检测层，再决定动态还是静态路线。

Agent 侧：`android/metadata-contract` → `android/java-layer` → `android/native-gates`。

入口顺序：

1. 读目标已有记录、README、历史脚本、日志、patch 表。
2. 判断任务类型：过检测/稳定注入，还是算法/签名分析。两条路线的工具选择不同。
3. Java/Kotlin 层：反编译、清单、组件、网络栈、签名调用点。
4. Native 层：先看加载与执行，不先看业务函数。

Native 门禁（按顺序）：

1. **加载链**：`.init` / `.init_array` / constructor → `JNI_OnLoad` / `RegisterNatives` → `dlopen` / `android_dlopen_ext` → 匿名 RX / `memfd` / 运行时重建。
2. **加密/壳化判断**：磁盘 `.so` 是否加密、壳化、自解密、运行时重建。命中时，禁止直接分析磁盘 `.so` 下结论；必须先 dump/fix 运行期可执行段并校验。
3. **匿名执行证据**：检查 `mmap`/`mprotect(PROT_EXEC)`、`memfd_create`、匿名 `rwx/r-x`、可疑 `[anon:.bss]`；关键逻辑在匿名段时，以 dump 后的产物为准。
4. **崩溃/退出**：`SIGKILL` / `SIGSEGV` / `SIGTRAP` / `BRK` / `abort` / `exit` / 低地址自毁，先用系统调用跟踪拿到 syscall、pc/lr/sp、线程、maps 归属，再决定 dump/fix 或静态分析。
5. **函数范围**：反编译前确认函数起止；范围异常时先修正，再分析语义。
6. **完整性/CRC**：检查目标 `.so`、系统库、加载器的校验链；有校验时先定位检测点，再决定 patch 位置。
7. **混淆**：OLLVM/CFF、dispatcher、间接跳转、虚假控制流，先还原再分析。
8. **patch 归属**：检测逻辑在目标 `.so` 就 patch 目标 `.so`；在匿名段就 patch dump 产物；不得为了兜底优先 patch 系统库。每条 patch 必须有证据、可解释、可回退。
9. **动态验证**：同一 so/函数/检测链连续 3 次失败后，停止动态叠加，回到静态闭环。

Frida / 设备规则：

- 使用前确认设备端服务活跃，并记录设备、系统、server、client 版本。
- 版本不匹配时，记录风险并让用户决定；不得自行升级/降级/替换设备端组件。
- spawn/attach 异常时，先检查锁屏/亮屏/解锁/设备状态，再归因于版本或脚本。
- attach/spawn 被快速杀死时，可评估更稳定的注入路径；但要记录特征差异和回退方式。
- 代理抓包前检查系统代理与宿主代理进程；抓完清理代理和证书；源 IP 变化可能导致服务端风控误判。
- 需要刷机、改系统、注入系统进程、使用定制系统能力时，先问用户并记录答复。

### 4.3 iOS

目标：从 IPA/越狱设备得到可独立重放的认证或业务协议。

Agent 侧：`ios/trigger-path` → `ios/auth-replay`。

顺序：

1. 读已有上下文、历史脚本、replay 结果、设备记录。
2. 确认设备、系统、越狱方式、工具版本；记录配对关系。
3. 获取二进制：FairPlay dump、解包、或直接从设备拉取。
4. 静态分析：ObjC/Swift 元数据、类/方法、字符串、网络栈、Keychain 访问点。
5. 运行时验证：hook 关键方法、枚举实例、追踪调用链、抓取请求参数。
6. 协议还原：区分静态密钥与会话密钥；记录 header、body、签名、加密落点。
7. 离线复现：Python replay；缺失符号时生成最小 stub；不得把长期 token/Keychain secret 写进文档。
8. 验证：固定输入重放 2–3 次；区分网络不可达、空响应、参数错误、签名错误、业务错误、服务端异常、成功。
9. 归档：目标目录、分析文档、索引、证据文件。

需要 GUI 反编译或主二进制深挖时，暂停让用户介入。

### 4.4 macOS

目标：先分流应用形态，再选工具链。

Agent 侧：`macos/form-triage` → `macos/native` 或 `macos/electron`。

1. 定位 `.app` / DMG，读 `Info.plist`、签名、架构、体积、资源。
2. 分流：
   - `Contents/Resources/app.asar` → Electron。
   - `Contents/Frameworks/` 内 Swift/ObjC 二进制 → 原生。
   - 单一大 Mach-O + 内嵌前端 → Tauri/其他混合壳。
   - Sparkle/CrashReporter 等 → 更新通道分析。
3. Electron：解包 asar；主进程读 IPC、窗口、更新、签名、加密；渲染层读常量表、接口清单、请求封装、自定义头；检查 `webPreferences`、contextBridge、子进程、更新配置。
4. 原生：恢复 Swift 类型/协议/字段元数据；字符串面找接口、密钥、URL；关键函数用 GUI 反编译或动态 trace；不要期待自动化还原 SwiftUI 源码。
5. 协议：服务器拓扑（业务 API / WS / 更新 / 静态资源 / 客服）；认证与签名；静态密钥 vs 动态会话密钥；加密算法落点。
6. 验证：优先无鉴权接口做握手和重放；登录类只在本地授权环境；凭证不入库。
7. 归档：`macos/<name>/ANALYSIS.md`、工具实测结论、索引。

### 4.5 小程序 / 混合壳

> 桌面微信（macOS）小程序默认走 4.5.1 的 **Clash/mihomo 进程规则 → mitmproxy** 路线；不要先改系统代理。

1. 优先从桌面客户端容器或设备拉取包；记录路径、版本、appId。
2. 解包后先看目录结构、入口、页面路由、请求封装、鉴权方式。
3. 区分：无鉴权、登录态、签名、云函数、WebView 混合。
4. 云函数/托管后端不可外部调用时，明确标记边界，不要伪造“已复现”。
5. 需要抓 token 时，按本地授权环境操作；文档只写形态和占位符，不写真实值。
6. 成果按 `<appId>_<name>` 归档，保留原始包与解包产物的路径说明。

#### 4.5.1 桌面微信小程序（macOS）：Clash → mitmproxy

桌面微信的小程序不在 `WeChat` 主进程里，而在 `WeChatAppEx` / `WeChatAppEx Helper` 中；系统代理会影响其他应用，也不保证被它采用。标准路线：

```text
WeChatAppEx Helper --(Clash PROCESS-PATH 规则)--> mitmproxy regular(127.0.0.1:8081) --> 上游
```

其他应用继续走 Clash 原规则，只有目标小程序容器进入 mitmproxy。

Agent 侧的同一条路线内置为 `miniapp/capture` playbook；本节保留细节和踩坑。

没有 Clash/mihomo 时，只能退到 mitmproxy `transparent` + pf（需要 root，且难以按进程收窄）或 Proxifier 这类按 App 代理工具；进程选择与收窄原则相同。

**1. 先识别精确进程路径**

```sh
ps -axo pid=,ppid=,comm=,args= | rg 'WeChatAppEx|WeApp'
```

macOS 常见三套：`/Applications/WeChat.app`、`WeChat2.app`、`WeChat3.app`，helper 同名。不要用 `PROCESS-NAME,WeChatAppEx Helper`（会三套一起抓）；从 Clash 的 `/connections` 取 `metadata.processPath`：

```sh
curl -s --unix-socket <clash-socket> http://localhost/connections \
  | jq -r '.connections[] | [.metadata.process,.metadata.processPath,.metadata.host] | @tsv'
```

**2. mitmproxy 侧**

```sh
mitmdump --listen-host 127.0.0.1 --listen-port 8081 \
  --set confdir="$HOME/.mitmproxy" \
  -w .bp/reverse/captures/<target>.flows -v
```

- CA 要能被 `WeChatAppEx` 信任；`~/.mitmproxy` 的 CA 实测可直接解 HTTP/2。不生效时按证书章节装 login/System keychain。
- 日志出现 `GET/POST ... HTTP/2.0` 才算解密成功；只有 CONNECT/TCP 行说明没解开（CA、pinning 或过滤规则问题）。
- `-v` 会把请求行、query（可能含 `c`/`sign`）和请求头（`sgcookie`/`x-smallstc` 等）原样打到 stderr；重定向到文件时按凭据处理，`0600`，抓完删除。`-w` 的 flow 同样敏感。
- WebSocket 在 `-v` 里只打印 `WebSocket text message`，不含 payload；看帧内容要读 flow 的 `websocket.messages` 或用 addon。

**3. Clash 侧：长期用持久化 profile，一次性抓包优先临时规则**

Clash Verge Rev 的 proxies 增强（`profiles/<proxies>.yaml`）：

```yaml
prepend:
  - name: bp-mitm
    type: http
    server: 127.0.0.1
    port: 8081
```

rules 增强（`profiles/<rules>.yaml`）最前面：

```yaml
prepend:
  - 'PROCESS-PATH,<metadata.processPath>,bp-mitm'
  # ...原有 prepend 规则...
```

规则必须在 `MATCH`、所有 `DIRECT` 和域名规则之前。应用 profile 后 Clash 会重新生成配置。

> 改 profile 或热加载都会让 mihomo 重建配置，可能瞬时断连（TUN/DNS 重建）。一次性任务优先用下面的临时规则，抓完立刻恢复并验证连通性；不要把调试规则长期留在 profile 里。

临时验证（不落 profile）：备份当前 `clash-verge.yaml`，用 `yq` 在最前面插入 `bp-mitm` 和规则，再通过 mihomo external controller 热加载：

```sh
jq -Rs '{payload: .}' /tmp/clash-modified.yaml > /tmp/reload.json
curl -X PUT --unix-socket <clash-socket> 'http://localhost/configs?force=true' \
  -H 'content-type: application/json' -d @/tmp/reload.json
```

验证：

```sh
curl -s --unix-socket <clash-socket> http://localhost/rules | jq -r '.rules[0]'
curl -s --unix-socket <clash-socket> http://localhost/connections \
  | jq -r '.connections[] | select((.metadata.process // "")|test("WeChatAppEx")) | [.metadata.host,(.chains|join(">"))] | @tsv'
```

**4. 旧连接不会迁移**

规则生效前建立的连接保持原链路。二选一：

- 关掉小程序再重开；
- 只删除目标进程的旧连接：`DELETE /connections/<id>`（先按 `metadata.process` 过滤）。

**5. 只抓一个小程序**

进程路径只圈到“这个微信实例的小程序容器”；同一容器里的预加载/其他小程序可能共用 NetworkService。再用以下任一条件收窄：

- `Referer: https://servicewechat.com/<appid>/...`
- URL/query 里的 `appId` / `mini_app_id`
- 业务域名（如 `goofish.com`、`taobao.com`、`mmstat.com`；`servicewechat.com` 是共用域名，单靠它不够）

用 mitmproxy addon 按这些字段过滤；不要用负向 `ignore_hosts`（见下）。

**6. 硬坑**

1. **TUN fake-ip 与 `ignore_hosts`**：mihomo TUN 下目标 IP 是 `198.18.x.x`；`ignore_hosts='^(?!target\.com$).*$'` 会连 IP 一起匹配，目标被当成 TCP 透传。要么全解密 + addon 过滤，要么用 `allow_hosts` 白名单，不要用负向 ignore。
2. **旧连接不迁移**：必须重开目标或删除目标连接。
3. **进程名重名**：三套微信的 `WeChatAppEx Helper` 同名，必须 `PROCESS-PATH`。
4. **证书/pinning**：微信自有域名可能 pin，业务域名一般可解；TLS 握手失败先归类为 pinning，不要反复重试。
5. **WebSocket**：`wss-*.dingtalk.com` 这类 101 升级会落成 WebSocket flow；ACCS 的 `.../accs/auth` 也是 101。看 `websocket.messages`，不要只找 HTTP。
6. **敏感数据**：`accessToken`/`refreshToken`/`sgcookie`/`bx-ua`/`x-ticid`/`openId`/`unionId`/`sign` 都是凭据或标识；捕获文件 0600，只放 `.bp/reverse/captures/` 或 git-ignore 目录，交付物用占位符。
7. **清理**：抓完恢复 Clash 原配置（首条规则、代理组选择）、停 mitmproxy、删除临时配置/日志（它们含代理凭据和 token）；保留的 flow 必须 0600。

**7. 抓包之后：边界与凭据**

- 本节只覆盖“把流量抓下来”。登录态、token 形态、RPC 重放和发送协议属于账号/业务语义，按需另建私有记录；交付文档只写字段形态和占位符。
- flow 和 `-v` 日志里能直接还原 `c`、`sgcookie`、`x-smallstc`、`bx-ua` 等凭据；要长期复用就抽成 `0600` 状态文件，打印只留长度/哈希/布尔值。
- 删除 flow/日志前先确认没有别的用途；这两类文件都按凭据管理。

**8. 收尾检查单**

1. 目标业务的 HTTP/2 请求和 101 WebSocket 都已落进 flow，且能定位到 `websocket.messages`。
2. 过滤条件只命中目标 appId / 业务域，未误抓同容器里的其他小程序。
3. Clash 已恢复：`/rules` 首条不是 `bp-mitm`，代理组选择回到原值。
4. mitmproxy 已停：`nc -z 127.0.0.1 8081` 失败。
5. 保留的 flow / `-v` 日志为 `0600`；临时配置和脚本已删。
6. `ANALYSIS.md` 记录了 appId、版本、进程路径和 capture 路径（不含真实 token）。

### 4.6 通用二进制 / 脚本

Agent 侧：`binary/generic`。

1. 先盘点：架构、ABI、导入导出、section、字符串、配置、资源。
2. 再定位：入口、初始化、网络、加密、授权、更新、插件。
3. 动态验证：最小输入、最小 hook、最小 patch；每次只改一个变量。
4. 静态与动态交叉验证；冲突时以运行时为准。
5. 交付：可复现脚本、patch 文件、offset/版本说明、回滚方式。

---

## 5. 工具与环境

- 版本隔离：设备端、宿主端、目标端工具版本必须记录；不匹配时先报告，不擅自更换。
- 人工节点：GUI 反编译器、刷机、改系统、真实账号登录、破坏性操作，必须暂停并让用户决定。
- 语言与包管理：尊重项目已有锁文件；新建独立分析脚本默认 Python 用 `uv`、TypeScript 用 `bun`。
- 联动 `bp` 现成护栏：
  - 长时或高试探任务开启 `--max-cost` / `/budget` 防止失控烧钱；
  - `frida-server`、`iproxy`、`mitmproxy` 等常驻伴随进程用 `bash` 的 `run_in_background` + `until_output` / `keep_alive` 管理，禁止 `sleep` 轮询；
  - `rebuild` / `verify` 阶段离线脚本回归优先配合 `/goal --verify "<cmd>"`。
- 临时文件：优先放项目内 git-ignore 目录或系统临时目录；分析产物与交付物分开。
- 代理/证书：抓包前检查残留，抓完清理；不把调试代理变成交付依赖。桌面微信小程序默认 Clash 进程规则 → mitmproxy（4.5.1），抓完恢复 Clash 原配置并停掉 mitmproxy。
- 日志：只摘决定性行；大日志落文件并给路径；不贴全量日志。
- 脱敏：token、cookie、设备号、手机号、邮箱、私钥、内部端点，一律用占位符或指向本地捕获文件。

---

## 6. 验证与复现

一个结论只有在“别人按记录能重跑”时才算成立。

验证要求：

1. **固定输入**：同一目标、同一版本、同一参数。
2. **重复次数（按接口性质区分）**：
   - **只读查询 / 幂等接口 / 离线算法与签名验证**：固定输入重放 2–3 次确认结果稳定，失败必须分类而不是盲目重试。
   - **有副作用或风控敏感接口（登录、短信、发帖、下单等）**：禁止盲目重复重放；先做离线参数/签名比对，必要时经用户授权执行单次验证。
3. **分页/边界**：首页、末页、空结果、超时、限流、重定向。
4. **错误分类**：网络不可达、TLS/握手、HTTP 空响应、参数错误、签名/加密错误、认证/权限、业务错误、服务端异常、成功。
5. **patch 稳定性**：重启、重进、冷启动、升级后复测；记录回滚方式。
6. **漂移**：关键资产 hash / 版本；区分正常轮换与真实更新。
7. **反例**：至少尝试一个“应该失败”的输入，确认结论不是碰巧。

---

## 7. 归档与命名

工作区区分两种形态：

- **逆向总仓模式**（工作区根存在 `APP_ANALYSIS_INDEX.md` 时）：按 `<platform>/<target>/` 归档并同步 `APP_ANALYSIS_INDEX.md`。
- **单项目模式**（普通独立仓库排障）：只写目标目录或 `.bp/reverse/<target>/ANALYSIS.md`，不向干净代码仓乱建多平台目录或 `APP_ANALYSIS_INDEX.md`。

总仓目录参考：

```text
<work_root>/
├── APP_ANALYSIS_INDEX.md
├── web/<target>/
├── android/<target>/
├── ios/<target>/
├── macos/<target>/
├── miniapp/<appId_name>/
└── <platform>/<target>/
    ├── ANALYSIS.md
    ├── evidence.json          # 可选
    ├── scripts/               # 可复现脚本
    ├── captures/              # 本地捕获，git-ignore
    └── artifacts/             # dump/patch/输出，git-ignore
```

命名：

- 目录与文件名用小写 kebab/snake，不用空格、不用个人姓名、不用内部代号。
- 目标名取稳定标识：包名、bundle id、域名、appId；不要用“某某项目”。
- 版本、build、架构写进 `ANALYSIS.md` 头部，不写进目录名。
- 大二进制、IPA/APK、dump、抓包、密钥材料不入版本控制。

`ANALYSIS.md` 至少包含：

1. 目标与版本
2. 范围与授权
3. 环境与工具版本
4. 架构/形态
5. 服务器拓扑与协议
6. 认证、签名、加密
7. 关键调用链/数据流
8. 动态行为与检测链
9. 复现步骤与脚本
10. 安全发现
11. 未决问题与下一步
12. 证据文件位置

索引：

- 更新最近的 `ANALYSIS.md`，不是只更新总索引。
- 不自动提交；只有用户明确要求时才 commit。
- 同步 `APP_ANALYSIS_INDEX.md`：平台、目标、版本、状态、技术栈、关键发现、引用路径。
- 总索引很大时用搜索/摘录，不要整文件读入上下文。

---

## 8. 完成报告

最终回复固定结构：

```text
结果：<一句结论>
证据：<E1/E2 关键证据，带文件路径或命令>
改动：<脚本/patch/文档路径>
验证：<重放次数、错误分类、patch 稳定性>
未决：<blocker 或需要用户决定的事项>
```

规则：

- 不把“未验证”写成“已完成”。
- 有 blocker 就明确写 blocker，不假装收尾。
- 不贴大段原始日志；只摘决定性行并给路径。

---

## 9. 停止条件

遇到以下情况，停止推进并提问：

- 目标归属或授权不清。
- 目标不可达、设备不可用、工具版本不匹配。
- 需要 GUI 反编译、刷机、改系统、真实账号登录等人工决定。
- 同一链路动态尝试连续失败 3 次（Hook 自动熔断）。
- 关键证据互相矛盾，无法用现有工具判定。
- 继续操作可能影响真实第三方、产生未授权访问或数据外传。
- 当交付要求为 Web `纯协议脚本 | replay`，但目标存在硬件级 attestation 等无法脱离浏览器独立重建的硬边界（报告边界，由用户决定是否改为 `报告` 交付或终止）。

---

## 10. 反模式

- 交付纯协议脚本时，把浏览器自动化、页面驱动、人工点击当作最终交付或兜底。
- 只看到 200 就宣称业务成功。
- 只看磁盘 `.so` 就下 Native 结论，跳过 dump/fix 与匿名段检查。
- 崩溃后直接 patch，没先定位 syscall / pc / lr。
- 为了“让它跑起来”优先 patch 系统库。
- 同一检测链连续失败仍继续叠加 hook/patch。
- 自行升级/降级设备端工具版本。
- 把 token、cookie、设备号、真实端点写进文档或提交。
- 删除旧结论，掩盖前后矛盾。
- 把多个目标混在一个目录里。

---

## 11. 审核清单

交付前逐项确认：

- [ ] Gate 已锁存，平台、版本、范围、工具、交付形态都明确
- [ ] 已读目标已有记录（总仓模式下已读总索引）
- [ ] 工具版本与设备版本已记录
- [ ] 结论标注了证据等级
- [ ] 关键请求/函数/分支有 E1 或 E2 证据
- [ ] 若交付形态为 Web 纯协议/replay，不依赖浏览器驱动
- [ ] Android Native 先判断加密/壳化/匿名执行，再静态分析
- [ ] 崩溃/退出先有 syscall 与 pc/lr/sp 归属
- [ ] patch 有归属、有证据、可回滚
- [ ] 动态失败 3 次后已回静态闭环
- [ ] 只读/幂等/离线算法重放 2–3 次；有副作用接口按单次授权 + 离线比对验证
- [ ] 分页/边界/错误分类/反例已验证
- [ ] `ANALYSIS.md` 已更新（总仓模式下已同步 `APP_ANALYSIS_INDEX.md`）
- [ ] 证据文件路径可复查
- [ ] 无凭据、token、cookie、设备号、真实端点
- [ ] 未解决项已明确写出
- [ ] 最终报告符合固定结构

---

## 12. Playbook pack（内置 + 统一 Overlay）

Reverse Mode 默认关闭，对普通编码模式零开销、零注入。仅在 `bp --reverse` 或 TUI `/reverse` 显式激活时启用。内置通用 playbook 随 bp 二进制发布，不依赖外部安装。

### 12.1 目录（首批 16 篇，与 manifest 严格 1:1 对齐）

```text
crates/bp-tools/playbooks/reverse/
├── manifest.toml
├── core/
│   └── gate-and-evidence.md
├── web/
│   ├── startup.md
│   ├── cookie-provenance.md
│   ├── verifier-replay.md
│   └── delivery-gate.md
├── android/
│   ├── java-layer.md
│   ├── native-gates.md
│   └── metadata-contract.md
├── ios/
│   ├── trigger-path.md
│   └── auth-replay.md
├── macos/
│   ├── form-triage.md
│   ├── native.md
│   └── electron.md
├── binary/
│   └── generic.md
└── miniapp/
    ├── capture.md
    └── extract.md
```

playbook 是 Markdown，只含通用方法与检查点，不含 SDK 端点、凭据、设备标识、作者或私有路径。

### 12.2 manifest

```toml
[pack]
name = "reverse"
version = "1"
min_bp = "0.1.0"

[[playbook]]
id = "web/startup"
platform = "web"
phase = "recon"
title = "Web startup and traffic triage"
path = "web/startup.md"
tags = ["gate", "traffic", "triage"]
```

`id` 全局唯一；`path` 相对 pack 根目录；`phase` 取阶段模型中的值（或 `all`）；`tags` 用于按症状检索。

### 12.3 加载与 Prompt Cache 保护

1. `bp-tools` 的 `build.rs` 校验 `manifest.toml` 与磁盘文件 1:1 一致，并生成 `include_str!` 条目。
2. 未启用 Reverse Mode 时，不向 `system`、消息上下文或工具列表注入任何内容（0 token 开销），也不读取 playbook 目录。
3. 启用后，`reverse` 工具加入工具列表并一直保留（以 `--reverse` 启动的会话从第一次请求就有；会话中途 `/reverse on` 只多一次全价重读，`/reverse off` 不再触发）。紧凑的状态摘要通过 `ReverseHook::on_user_message` 附在每条用户消息上一起存入历史，playbook 目录（仅 `id — title (platform/phase/tags)`，不含正文）只在开启后的第一条用户消息里出现一次。**绝不修改 `system prompt`，也不使用每次请求都变化的尾部注入**。
4. 模型按需调用 `reverse(action="playbooks")` 或 `reverse(action="playbook", id="...")` 读取正文；未知 `id` 返回最近匹配与可用目录，不返回空。

### 12.4 统一 Overlay 覆盖顺序

同一逻辑 `id` 的解析顺序（统一遵循 `manifest.toml` 格式，可选同目录 `playbooks/<id>.md` 快捷覆盖）：

1. `<work_root>/.bp/reverse/manifest.toml`（项目级 overlay，最高优先级）
2. `~/.config/bp/reverse/manifest.toml`（用户级私有 overlay，适合指向本机私有 reverse 参考库）
3. 内置 pack

安全规则：
- overlay 只在本机存在，不进 bp、不进最终输出。
- `path` 相对 manifest 所在目录（禁止通过 `..` 或符号链接逃逸目录）。只有用户级 overlay（`~/.config/bp/reverse/manifest.toml`）可以在 `[pack]` 中声明 `external_root` 指向本机目录；项目级 overlay 的 `external_root` 一律忽略并给出警告，因为被分析的仓库本身不可信，不能让它把本机任意文件送进模型上下文。
- 模型始终只看到逻辑 `id`，永远看不到本机绝对路径。

### 12.5 状态查询与更新

- 内置 pack 的版本跟随 bp 版本；升级 bp 就升级 pack，无需额外安装命令。
- 通过 `bp reverse pack status` 与 `bp reverse pack list` 查看 pack 版本、内置条目及生效的本地 overlay（不污染 `bp --version`）。

### 12.6 脱敏与校验

构建与测试时自动执行：

- 扫描内置 pack 所有文件，命中敏感凭据/key/token 模式、绝对私有路径、品牌/联系方式/推广模式即失败。
- 校验 `manifest.toml`：`id` 唯一、`path` 存在、`phase`/`platform` 合法、单文件大小 ≤ 16 KB。
- 校验目录与正文严格 1:1 一致：没有未登记的 `.md`，没有 manifest 指向的缺失文件。
