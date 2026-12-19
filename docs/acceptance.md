# 接入与验收

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md)

**状态：以下均为待执行的验收用例，没有任何一项已被标记为通过。** 当前仓库没有可运行的原型。按本地协议、公网 HTTPS、Gemini 实测三层记录结果，不能用其中一层替代另一层。

## M1：只验证 Gemini 能否调用 `ping`

### 1. 本地协议

交付物应包含 Actix Web 网关、MCP 适配、自动化协议测试、Dockerfile、最小 Compose 和 Caddy 示例。以一次性测试目录启动，只启用 Key 和 `ping`，不接入 Docker Socket、Worker、工作区或真实凭据。

使用支持 Streamable HTTP 的 MCP 客户端。请求声明 `Content-Type: application/json`，`Accept` 包含 `application/json` 和 `text/event-stream`。初始化后使用协商出的协议版本。以下是请求示例，不含真实地址或密钥：

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"gemcp-check","version":"0.1"}}}
```

```json
{"jsonrpc":"2.0","method":"notifications/initialized"}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ping","arguments":{}}}
```

- [ ] 缺失或错误 Key 被拒绝，不能枚举工具。已轮换的旧 Key 无效。
- [ ] `initialize` 返回服务信息和兼容的版本；初始化通知被接受，不产生伪造的 RPC 结果。
- [ ] `tools/list` 只列出 `ping`；`tools/call` 返回文本 `pong`。仅测试协议层 `ping` 不算通过。
- [ ] 只接受预期的路由，尾斜杠不会触发含凭据的跨站跳转。坏请求、超大请求和未知工具不会使服务退出。
- [ ] 多个 Actix 工作线程、连续和并发调用都能正常工作。进程重启后已保存的 Key 仍有效。

### 2. 公网 HTTPS

- [ ] 仅部署 Gateway，按 [Caddy 配置](deployment.md) 反代独立子域名。先用无效占位路径核查代理、应用与监控日志脱敏，再使用真实测试 Key。
- [ ] 从外部网络核对 DNS、证书链、主机名及 HTTPS 可达性，不跳过证书验证。直接访问公网 8765 失败。
- [ ] 在 HTTPS 端点重复初始化、工具枚举和调用。确认 Caddy 没有改写路径、丢失 POST 请求或返回整站登录页。

### 3. Gemini 网页端

1. 打开 [Gemini Developer Mode](https://gemini.google.com/devmode)，创建测试连接。只在受控界面填写 `https://mcp.example.com/mcp/<一次性测试密钥>`，不要把实际 URL 发到聊天或工单中。
2. 记录界面是否允许不配置 OAuth、能否保存端点、能否同步 schema。若只能使用 OAuth，停止 Key 测试，不能填写虚假凭据。
3. 确认工具列表只有 `ping`。要求 Gemini **实际调用**该工具；对照脱敏调用记录，确认发生了 `tools/call`，不能只看模型输出的文字。
4. 删除测试连接，轮换或销毁密钥，确认旧地址不可用。

| 结果 | 后续动作 |
| --- | --- |
| 工具被真实调用，返回 `pong` | 记录客户端、日期、协商版本与脱敏证据。允许将 Key 作为可选模式，进入 M2。 |
| HTTPS 和 MCP 客户端均正常，Gemini 明确要求 OAuth | 记录 Key 不兼容，不启用正式 Key 模式。先在同一个 `ping` 原型上接入 OAuth。 |
| TLS、协议或路由失败，或没有 Gemini 实测条件 | 标记阻塞，定位具体层次。不能推断 Key 可用或不可用，也不开放 Shell。 |

## M2：OAuth 验收

- [ ] 读取授权服务器和受保护资源元数据，检查外部 HTTPS 基址、资源匹配及实际端点。未授权 `POST /mcp` 返回 `401` 与资源发现挑战。
- [ ] 预注册客户端、精确回调 URI、口令批准、PKCE S256、授权码兑换、刷新、重启后继续授权及主动撤销全部验证。
- [ ] 错误回调、错误 PKCE、缺失 CSRF、过期授权码、重复兑换、刷新令牌重放、错误资源及被撤销的凭据均被拒绝。OAuth 模式不存在 Key 旁路。
- [ ] Gemini 实际完成 OAuth 并调用 `ping`。若客户端要求 DCR，记录具体不兼容点，仅在实现注册端点并测试后声明支持。

## M3–M5：上线前验收

| 阶段 | 必测场景 | 通过条件 |
| --- | --- | --- |
| M3 网络 | 真实 Linux Docker 主机上的公网 HTTPS、受控内网测试服务、宿主机服务、其他容器和云元数据目标 | 公网按策略可用；敏感目标连接被阻断，不读取元数据内容。覆盖 IPv4 与 IPv6。 |
| M3 重启 | Docker 重启、整机重启、规则恢复失败、规则重载 | 不出现未经隔离的可执行沙箱；失败时拒绝启动或停止 Worker，诊断明确。 |
| M3 权限 | 查看容器身份、挂载、Capability、网络及端口 | Worker 无网关凭据、无 Docker 管理权；网关不挂载工作区；无额外公网管理口。 |
| M4 文件 | 路径越界、符号链接、并发替换、二进制文件、多处匹配 | 拒绝越界；冲突不部分写入；大输出有截断说明。 |
| M4 命令 | 短命令、自动后台、显式后台、取消、超时、非零退出、日志上限与重启 | 任务不会重复启动，状态、退出码、清理与 [工具约定](tools.md) 一致。 |
| M4 网页 | 正常页面、重定向至受限地址、超时、过大正文 | 只返回受限的公网正文，不访问内部目标。 |
| M5 运维 | 在线安装、离线导入、重复安装、更新、重建、备份恢复、卸载 | 不覆盖业务配置；预期数据保留；备份可恢复；离线安装不拉取镜像。 |

每项记录环境、版本、预期、实测、结论和脱敏证据。Podman 测试可以辅助开发，但不能替代目标 Docker Engine 的网络、重启与资源限制验收。
