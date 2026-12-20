# 交接说明：开发与验证状态

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

更新于 2026-12-20。本文记录当前代码、服务器部署和验证的实际状态，以及尚未完成的工作。

本文不记录真实域名、IP、服务器别名或其他业务系统的名称，这些只保存在目标服务器本地的配置中。

## 当前状态一览

| 项目 | 状态 |
| --- | --- |
| M1 接入（Key 认证、`ping`） | 已实现，已通过 Gemini 网页端实测 |
| 原 M2 OAuth 授权服务器 | **已放弃**，静态测试密钥即为正式认证方式 |
| M3 沙箱（双容器、Unix Socket、出站隔离、非 root、资源限制） | 已实现，真实主机已验证网络、权限、运行期隔离、规则重载、容器和守护进程重启及整机重启 |
| M3 的 Docker 守护进程重启和整机重启验收 | **已通过**，2026-12-20 维护窗口执行 |
| M4 工具 | 已实现并验证，网关列出 `ping` 和 [10 个工具](tools.md)，审查修复后已重新部署并通过公网复测 |
| M5 发布 | 未开始，待实现 `gemcpctl`、在线与离线发布包及 CI |

## 分支与提交

截至 2026-12-20，`main` 已包含 M4 工具、审查修复和公网六步冒烟脚本，提交以 `git log` 为准。`feat/sandbox-cargo-mirror` 已通过 `08179a7` 合入 `main`，本地分支仍保留。此次更新尚未推送到 `origin`。历史曾做脱敏处理，引用提交以当前 `main` 为准。

## 代码审查与修复

2026-12-20，gpt-6.2-sol 代码审查发现的高、中、低优先级问题已分三次修复。

- `71e7e71`：隔离失败时取消运行中的任务并阻止创建新任务，恢复后重新接收任务。Worker 关闭时清理进程组。任务 ID 加入实例随机前缀，日志按任务预留容量并报告写入失败，前台等待受网关超时预算限制。
- `a2eca1d`：用 `openat2` 限制路径，原子替换前复核临时文件 inode。限制文件大小、遍历、diff 和阻塞操作并发，隔离快照的 Git 配置，修正长行截断后的续读位置。
- `c9514ab`：流式限制网页响应头和正文，忽略重定向正文，收紧 IPv6 检查。内部协议每帧上限降为 4 MiB，网关校验结构化结果的类型和大小。

184 项测试全部通过。使用镜像源参数重建两个 `linux/amd64` 镜像，沙箱通过 `GEMCP_FROM` 复用网关二进制。服务器用 Compose 重建两个容器后，`firewall.sh check`、公网六步冒烟及 M4 专项冒烟均通过。新增的 `list_files` 调用可以发现只支持 `ping` 的旧 Worker。

[剩余风险](security.md#工作区与命令)包括非 Linux 或旧内核回退时祖先目录可能被移出工作区、同一 UID 的进程在检查后并发改写文件，以及脱离任务进程组的子进程逃过清理。Compose 仍禁用沙箱 IPv6，地址校验测试不代表已验证 IPv6 公网连通性。

## 已验证的内容（`main`）

### 自动检查

- `cargo fmt --check`、`cargo clippy --offline --all-targets -- -D warnings`、`cargo test --offline` 全部通过，共 184 项测试。
- 文件工具覆盖路径越界、符号链接、二进制跳过、编辑冲突、哈希、diff、截断和输出预算。
- 任务覆盖前台等待、后台执行、并发忙、取消、超时、进程组清理、Worker 关闭、8 MiB 日志截断、游标与 UTF-8 边界、保留期和容量淘汰。
- 网页抓取覆盖公网地址判定（含元数据、CGNAT 和文档网段）、混合 DNS 结果整批拒绝、逐跳重验、HTML 提取与字符集、大小和时间限制、curl 参数与地址固定。网关测试覆盖 MCP 协议。

### M1 接入

- release 二进制验证通过初始化与通知、工具枚举与调用、错误密钥、Host 和路径校验、坏 JSON 后服务存活及密钥轮换。
- Gemini 网页端于 2026-12-19 真实调用了 `ping`，网关日志记录了 `tool_called name=ping`，此前没有任何 `key rejected`。
- 公网 HTTPS 入口为 `https://<公网域名>/mcp/<key>`，由服务器上现有的 Caddy 反代，证书由 Let's Encrypt 签发并校验通过。

### M3 沙箱（真实 Docker 主机）

| 验收项 | 结果 |
| --- | --- |
| M3 网络 | 从 Worker 容器内探测 9 个禁止目标全部被阻断：宿主机各网桥网关和内网 IP 的 22 端口、公网 IP 的 22 和 443 端口、云厂商元数据、链路本地元数据、反代容器。公网访问正常（镜像站和 PyPI 返回 200），DNS 正常。容器内 IPv6 地址数为 0，v6 连接被阻断 |
| M3 容器重启 | 正常重启后 Worker 恢复并返回 `pong`。移除防火墙规则后重启，Worker 自检列出 7 个可达目标并以 exit 1 拒绝启动，由 compose 反复重启直到规则恢复；期间网关返回 `sandbox unavailable`，不会伪造 `pong`。规则重新应用后 Worker 自动恢复 |
| M3 运行期隔离 | Worker 运行中移除规则，约 30 秒内进入隔离状态，公网 `ping` 返回 `sandbox unavailable`；重新应用规则后 30 秒内自动恢复，Worker 进程 PID 和重启计数不变 |
| M3 规则重载 | `systemctl restart gemcp-firewall.service` 后规则数量完整，`firewall.sh check` 通过，容器内 `probe-isolation` 返回 `isolated` |
| M3 Docker 守护进程重启 | 2026-12-20 维护窗口执行 `systemctl restart docker`。14 个容器全部恢复 Up；`INPUT`、`DOCKER-USER` 和 `GEMCP-SBX` 规则未被清空，无需重新应用；Worker 重启后自检通过，`firewall.sh check` 和当时的公网五步冒烟通过 |
| M3 整机重启 | 2026-12-20 维护窗口重启整机。`gemcp-firewall.service` 在 Docker 启动后执行并应用规则；Worker 容器先于规则就绪启动时自检失败，以 exit 1 反复重启，规则生效后自动恢复监听。`firewall.sh check`、当时的公网五步冒烟和 M4 只读调用均通过；宿主机 8765 端口未监听，14 个容器全部恢复运行 |
| M3 权限 | Worker 以 uid 10001 运行，丢弃全部 Capability，开启 `no-new-privileges`，根文件系统只读，pids 256、内存 384 MiB、内存加 Swap 1280 MiB、CPU 1.5 核。只挂载 `data/workspace`、`data/cache`、`data/run`，只接入沙箱网络，没有 Docker socket，访问不到密钥目录，环境变量中没有密钥。网关只挂载 `data/auth` 和 `data/run`，看不到工作区，只接入反代所在的网络，没有发布任何端口，宿主机 8765 端口未监听 |
| 公网端到端 | 当时从外网运行旧版 `scripts/mcp-smoke.sh`，五步全部通过，`ping` 由 Worker 应答。网关、反代、Worker 日志中密钥出现次数均为 0 |
| 对同机业务的影响 | 部署前后同机现有业务栈的三个站点 HTTP 状态一致，其 12 个容器全程保持 Up |

### 沙箱镜像内容

`gemcp-sandbox:0.2.0` 包含 Bash、Git、rg、fd、curl、Python 3.11（含 venv 和 pip）、Rust 1.100（含 clippy、rustfmt）、clang/LLVM/lld 14、libclang 和 uv 0.14。Rust 默认用 clang 加 lld 链接，已在容器内用 cargo 编译并运行 hello world 验证。uv 已在容器内创建虚拟环境并安装 PyPI 包验证。

### M4 宿主机端到端

在临时工作区启动 Worker 和网关二进制，通过真实 Unix 套接字和 TCP 验证 11 项工具清单。写入、读取、编辑、列表、搜索、快照、命令执行、后台任务与状态查询、取消、超时、输出截断均通过。路径越界和受限网页目标被拒绝，公网抓取成功。网关和 Worker 日志中密钥出现次数均为 0。

### M4 本地双镜像

用合并后的 Dockerfile 重建 `linux/amd64` 的 `gemcp-gateway:0.2.0` 和 `gemcp-sandbox:0.2.0`。沙箱通过 `GEMCP_FROM` 复用网关二进制，通过 `CARGO_REGISTRY_MIRROR` 指定稀疏镜像源。

两个容器均以非 root、只读根文件系统、丢弃全部 Capability 的配置运行。文件工具、`rustc --version`、`python3 --version`、后台任务与状态查询、公网 `web_fetch` 均通过。元数据目标被阻断，日志未检出密钥。

### M4 真实服务器与公网 HTTPS

1. 在原主机用 `docker load` 导入两个镜像，将旧版 `compose.yaml` 备份到 `<备份目录>` 后更新 `<部署目录>/compose.yaml`。运行 `docker compose up -d` 重建网关和 Worker，`sudo ./firewall.sh check` 确认隔离有效。
2. 从公网运行 [mcp-smoke.sh](../scripts/mcp-smoke.sh) 六步全部通过，工具枚举已核对全部 11 个名称，`ping` 返回 `pong`，`list_files`（`{"limit":1}`）验证 Worker 可执行 M4 工具。
3. 通过公网 HTTPS 另行调用 `workspace_snapshot`、`write_file`、`read_files`、`edit_file`、`list_files`、`search_code`，用 `exec_command` 查看内核与 rustc 版本，启动后台任务并用 `job_status` 查询。`web_fetch` 跟随公网重定向后返回 HTTP 200，结构化字段 `status` 为 200，正文带 `[untrusted web content]` 标记。用 IPv4 映射的 IPv6 地址访问元数据被阻断，路径越界和查询未知任务均按预期报错。测试文件已从工作区移除。

### Gemini 网页端 M4 调用

2026-12-20 更新连接端点后，Gemini 网页端成功连接并实际调用了 `write_file` 和 `exec_command`，网关日志记录了对应 `tool_called`。若仍保留旧连接，旧密钥已失效，请删除后只保留新连接。

若 Gemini 报告 DNS 解析 3 秒超时，先检查阿里云 DNS 的解析线路和默认线路记录，确认 `<公网域名>` 在不同线路都能解析。若跨地区超时反复出现，可考虑将权威 DNS 迁至提供全球 Anycast 的服务商。

### Cargo 镜像源（已解决）

此前的依赖拉取超时已通过镜像源解决。本地沙箱首次启动生成了含镜像源的 `/cache/cargo/config.toml`，已有文件不会覆盖。服务器 Worker 通过 rsproxy 成功执行 `cargo add serde_json@1 && cargo fetch`。uv 0.14 正常可用，国内 PyPI 镜像更快。

## 服务器现状

- 部署目录保留原有 `.env`。新版 `compose.yaml` 已为 `GEMCP_MAX_OUTPUT_BYTES`、`GEMCP_MAX_JOBS`、`GEMCP_COMMAND_WAIT_SECS` 和 `GEMCP_COMMAND_TIMEOUT_SECS` 提供[默认值](deployment.md#3-配置与启动)，无需新增必填项。
- `data/auth` 和 `data/run` 权限为 `0700`，`data/workspace` 和 `data/cache` 为 `0755`，属主均为 UID 10001。网关接入反代网络，Worker 仅接入沙箱网络。
- 防火墙在 `INPUT` 首条规则阻断沙箱到宿主机的流量，在 `DOCKER-USER` 首条规则转入 `GEMCP-SBX`。`gemcp-firewall.service` 已启用，2026-12-20 整机重启验证了开机恢复顺序：规则在 Docker 启动后应用，Worker 在规则就绪前拒绝服务，规则生效后自动恢复。
- 反代配置可能在后续发布时被覆盖，发布后需复查并重载。建议用独立配置和 `import` 保留站点。完整 URL 是凭据，反代错误日志也可能泄露 URI。密钥轮换和日志检查见[部署与运维](deployment.md)。
- Gemini 网页端已实测 `ping`。若已有连接仍只显示旧清单，可刷新连接的工具列表和参数定义，再核对 11 项工具。
- 仓库中不保留真实域名、IP、服务器别名和其他业务系统名称或路径；向仓库添加内容前先检查。

常用操作：

```bash
cd '<部署目录>'
docker compose exec gateway gemcp key show    # 打印带密钥的端点 URL
docker compose exec gateway gemcp key rotate  # 轮换密钥，立即生效
sudo ./firewall.sh check                      # 核对规则并在 Worker 内探测
docker compose logs gateway worker
```

开发环境：镜像在 Apple Silicon 上交叉编译，apt 阶段不能使用 https 镜像源，因为基础镜像没有证书。官方 Debian 源不稳定时使用 `--build-arg DEBIAN_MIRROR`；Cargo 官方索引不可达时沙箱构建使用 `CARGO_REGISTRY_MIRROR`。本机 shell 若设置了代理，访问本地服务需加 `curl --noproxy '*'`。Codex 沙箱禁止绑定端口，涉及监听的测试需要在宿主机重跑。

## 后续工作

1. 开始 M5，开发 `gemcpctl`、在线与离线发布包及 CI，演练升级、备份恢复和保留数据卸载。
