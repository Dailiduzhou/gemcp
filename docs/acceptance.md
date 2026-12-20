# 接入与验收

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md)

截至 2026-12-20，M1 已通过，M2 已取消，M3 已通过全部验收，M4 已实现并通过验证，M5 未开始。以下结果来自[交接记录](handoff.md)，复测步骤见[部署与运维](deployment.md)。

## M1 接入（2026-12-19 通过）

### 本地协议

- [x] 在宿主机运行 `cargo test --offline`，当前 184 项全部通过，覆盖真实 TCP、Unix 套接字和并发调用。
- [x] 用 release 二进制完成 `initialize`，`notifications/initialized` 返回 `202` 空体。`tools/list` 包含 `ping`，`tools/call` 返回文本 `pong`。
- [x] 错误密钥返回 `401`，轮换立即生效。尾斜杠返回 `404` 且不跳转，错误 Host 返回 `403`，坏 JSON 返回 `400` 后服务仍可用。日志中未发现密钥。

### 公网 HTTPS

- [x] 现有 Caddy 反代 `https://<公网域名>/mcp/<key>`，证书校验通过。宿主机未监听 8765 端口。
- [x] 公网初验时，[mcp-smoke.sh](../scripts/mcp-smoke.sh) 的五步检查均通过。2026-12-20 用当前脚本复测，六步均通过，依次为 `initialize`、`notifications/initialized`（202）、`tools/list`（11 个名称）、`ping`（`pong`）、`list_files`（`{"limit":1}`）和错误密钥（401）。双容器部署中由 Worker 返回 `pong`，网关、反代和 Worker 日志中密钥出现次数均为 0。

### Gemini 网页端

- [x] 在 Gemini Developer Mode 配置带密钥的端点，网页端实际调用了 `ping`。网关记录 `tool_called name=ping`，此前没有 `key rejected`。

## M2 OAuth（已取消）

M1 实测后已放弃 OAuth，静态路径密钥是唯一正式认证方式。无需验收 OAuth。

## M3 沙箱（真实 Docker 主机）

| 项目 | 结果 | 实测证据 |
| --- | --- | --- |
| M3 网络 | 通过 | Worker 内 9 个禁止目标全部阻断，覆盖网桥网关、宿主机内外网地址、两处元数据服务和反代容器。DNS 正常，公网镜像站和 PyPI 返回 200。IPv6 地址数为 0，IPv6 连接失败。 |
| M3 容器重启 | 通过 | 正常重启容器后恢复 `pong`。移除规则后重启，Worker 检出 7 个可达目标，以退出码 1 拒绝启动，Compose 持续重试，网关返回 `sandbox unavailable`。恢复规则后自动恢复。 |
| M3 运行期隔离 | 通过 | 运行中移除规则，约 30 秒后进入隔离并拒绝 `ping`，返回 `sandbox unavailable`；重新应用规则后 30 秒内自动恢复，Worker 进程未重启。 |
| M3 规则重载 | 通过 | 执行 `systemctl restart gemcp-firewall.service` 后，`INPUT`、`DOCKER-USER` 与 `GEMCP-SBX` 规则完整，容器内探测为 `isolated`。 |
| M3 Docker 守护进程重启 | 通过 | 2026-12-20 维护窗口执行 `systemctl restart docker`。14 个容器全部重启并恢复 Up，既有防火墙规则未被清空，无需重新应用；Worker 隔离自检通过，`firewall.sh check` 与当时的公网五步冒烟通过。 |
| M3 整机重启 | 通过 | 2026-12-20 维护窗口重启主机。开机后 Docker 启动，`gemcp-firewall.service` 在 Docker 之后应用规则。Worker 容器先于规则就绪启动时自检失败并反复重启（退出码 1），规则应用后自动进入监听；`firewall.sh check`、当时的公网五步冒烟和 M4 只读调用通过。宿主 8765 端口未监听，14 个容器全部恢复运行。 |
| M3 权限 | 通过 | Worker 以 UID 10001 运行，无 Capability，启用 `no-new-privileges`，根文件系统只读。PID 上限 256，内存 384 MiB，含 Swap 合计 1280 MiB，CPU 1.5 核。 |
| M3 挂载与网络 | 通过 | Worker 仅挂载工作区、缓存和运行目录，无密钥或 Docker 套接字。网关只挂载认证和运行目录。两者分别接入沙箱和反代网络，均未发布端口。 |

## M4 工具（2026-12-19 通过，2026-12-20 复测）

| 项目 | 结果 | 实测证据 |
| --- | --- | --- |
| 自动检查与协议 | 通过 | 格式检查、Clippy 和 184 项测试通过，覆盖 MCP 协议、输出预算与 UTF-8 截断。 |
| 文件 | 通过 | 宿主机真实 TCP 和 Unix 套接字验证快照、列表、搜索、读写与编辑。测试覆盖越界、符号链接、二进制跳过、哈希冲突、重叠编辑和 diff。 |
| 命令 | 通过 | 宿主机验证执行、后台查询、取消、超时和输出截断。测试覆盖前台等待、后台运行和并发超限返回 `busy`。 |
| 任务 | 通过 | 测试覆盖进程组清理、Worker 关闭、8 MiB 尾部日志、游标与 UTF-8 边界、保留期和容量淘汰。 |
| 网页 | 通过 | 测试覆盖受限 IP、混合 DNS、重定向重验、curl 地址固定、HTML 与字符集、大小与时间限制。 |
| 本地双容器 | 通过 | 两个 0.2.0 镜像在只读、非 root、无 Capability 下验证文件、Rust 和 Python 命令、后台任务、网页抓取与元数据阻断。日志未检出密钥。 |
| 真实服务器公网 HTTPS | 通过 | 隔离检查与六步冒烟通过，核对 11 个工具名并调用 `list_files`。另测文件、命令、后台任务、公网抓取（重定向后返回 200 和不可信标记）、通过 IPv4 映射的 IPv6 地址访问元数据被阻断、越界和未知任务。测试文件已清理。 |
| [代码审查修复](handoff.md#代码审查与修复) | 通过 | 2026-12-20，184 项测试通过。重建两个 `linux/amd64` 镜像，在服务器用 Compose 重建容器，`firewall.sh check`、公网六步冒烟及 M4 专项冒烟均通过。 |
| Gemini 网页端 M4 调用 | 通过 | 2026-12-20 刷新连接后，Gemini 网页端实际调用了 `write_file` 和 `exec_command`，网关日志记录了对应 `tool_called`。 |

## M5 发布（未开始）

- [ ] 在干净主机上验证 `gemcpctl` 在线安装、离线导入和重复安装。保留已有配置和凭据，离线安装不拉取镜像。
- [ ] 验证发布包和 CI，演练升级、重建、备份恢复与卸载。确认工作区可恢复，默认卸载保留持久数据。

每项记录环境、版本、预期、实测、结论和脱敏证据。
