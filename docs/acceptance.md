# 接入与验收

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md)

以下为各阶段验收标准。标注为“自动”的项目由 `cargo test --offline` 和 `bash tests/scripts/ctl_test.sh` 覆盖；其余项目需在目标部署环境按[部署与运维](deployment.md)逐项验证。本文不记录具体部署环境、时间点或个人运维记录。

## M1 接入

### 本地协议（自动）

- [x] `cargo test --offline` 覆盖真实 TCP、Unix 套接字、并发调用、Host 与路径校验、错误密钥、密钥轮换和协议错误处理。
- [ ] release 二进制：`initialize` 正常返回，`notifications/initialized` 返回 `202` 空体，`tools/list` 包含 `ping`，`tools/call` 返回 `pong`，坏 JSON 后服务仍可用。

### 公网 HTTPS（手动）

- [ ] Caddy 反代 `https://<公网域名>/mcp/<key>`，证书校验通过，宿主机不监听网关端口。
- [ ] 用 [mcp-smoke.sh](../scripts/mcp-smoke.sh) 通过六步检查：`initialize`、`notifications/initialized`（202）、`tools/list`（11 个名称）、`ping`（`pong`）、`list_files`（`{"limit":1}`）和错误密钥（401）。
- [ ] 网关、反代和 Worker 日志中不出现密钥。

### Gemini 网页端（手动）

- [ ] 在 Gemini Developer Mode 配置带密钥的端点，网页端调用 `ping`，网关记录 `tool_called name=ping` 且没有 `key rejected`。

## M2 OAuth（已放弃）

静态路径密钥是唯一正式认证方式，无需验收 OAuth。

## M3 沙箱（目标 Docker 主机）

| 验收项 | 期望结果 |
| --- | --- |
| 网络 | Worker 内不能连接 `GEMCP_FORBIDDEN_TARGETS` 中的任何目标，包括宿主机、其他 Docker 网络、云元数据和链路本地地址；公网访问和 DNS 正常；容器内 IPv6 连接被阻断 |
| 容器重启 | 正常重启后 Worker 恢复并响应 `ping`；规则缺失时 Worker 自检失败并拒绝启动，网关返回 `sandbox unavailable`，不伪造 `pong`；规则恢复后自动恢复 |
| 运行期隔离 | 运行中移除规则后 Worker 进入隔离状态并拒绝请求，重新应用规则后自动恢复 |
| 规则重载 | `systemctl restart gemcp-firewall.service` 后规则完整，`firewall.sh check` 通过，容器内探测返回 `isolated` |
| Docker 守护进程重启 | Docker 重启后容器恢复，既有规则或开机服务使隔离继续有效，`firewall.sh check` 通过 |
| 整机重启 | 开机后规则先于 Worker 就绪或在规则缺失时 Worker 拒绝服务，规则生效后自动恢复 |
| 权限 | Worker 以 UID 10001 运行，无 Capability，启用 `no-new-privileges`，根文件系统只读，受 CPU、内存、Swap 和 PID 上限约束 |
| 挂载与网络 | Worker 只挂载工作区、缓存和运行目录，无密钥和 Docker 套接字；网关只挂载认证和运行目录；两者分别接入沙箱和反代网络，均不发布端口 |

## M4 工具

| 验收项 | 期望结果 |
| --- | --- |
| 自动检查与协议（自动） | 格式检查、Clippy 和 Rust 测试通过，覆盖 MCP 协议、输出预算与 UTF-8 截断 |
| 文件（自动） | 覆盖路径越界、符号链接、二进制跳过、编辑冲突、哈希、diff、截断和输出预算 |
| 命令（自动） | 覆盖前台等待、后台运行、并发忙、取消、超时和输出截断 |
| 任务（自动） | 覆盖进程组清理、Worker 关闭、尾部日志、游标与 UTF-8 边界、保留期和容量淘汰 |
| 网页（自动） | 覆盖受限 IP、混合 DNS、重定向重验、curl 地址固定、HTML 与字符集、大小与时间限制 |
| 双容器（手动） | 在只读、非 root、无 Capability 下验证文件、Rust 和 Python 命令、后台任务、网页抓取与元数据阻断，日志未检出密钥 |
| 公网端到端（手动） | 隔离检查与六步冒烟通过，核对 11 个工具名并调用 `list_files`；文件、命令、后台任务、公网抓取、元数据阻断和错误路径符合预期 |

## M5 发布

- [x] 自动检查（自动）：格式检查、Clippy、Rust 测试和 `bash tests/scripts/ctl_test.sh` 通过；覆盖 `check`、离线/在线 `install`、重复安装、`upgrade` 备份、`doctor`/`info`、`backup`/`restore` 回滚、拒绝路径穿越/绝对路径/符号链接/硬链接/空归档、保留数据卸载，以及在线/离线打包与 `SHA256SUMS` 校验。
- [x] 发布脚本（自动）：`scripts/package.sh` 生成 `linux/amd64` 在线与离线 tar、`.sha256` 和 `manifest.env`；离线包包含镜像 tar，包内 `SHA256SUMS` 可校验。
- [x] CI 工作流：`.github/workflows/ci.yml` 运行格式、Clippy、Rust 测试、脚本测试和网关镜像构建；`.github/workflows/release.yml` 在 `v*` tag 上推送 GHCR 并发布在线/离线包。
- [ ] 在干净主机验证 `gemcpctl` 在线安装、离线导入和重复安装；保留已有配置和凭据，离线安装不拉取镜像。
- [ ] 在目标主机演练升级、完整 `backup`/`restore`（含拒绝不安全归档与失败回滚）和保留数据 `uninstall`；确认工作区可恢复，默认卸载保留持久数据。

每项验证应记录环境、预期、实测、结论和脱敏证据；此类记录不提交到仓库。
