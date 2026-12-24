# 架构与实施顺序

[首页](../README.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

## 当前调用链

Gemini Web 通过 `https://<公网域名>/mcp/<key>` 调用网关。网关列出 `ping` 和 [10 个 M4 工具](tools.md)。

```mermaid
flowchart LR
    G[Gemini Web] -->|HTTPS 443| C[Caddy]
    subgraph ECS[Linux ECS]
      C -->|内部 HTTP| A[Gateway: gemcp serve]
      A -->|仅网关可读写| D[(静态密钥)]
      A -->|Unix socket| W[Sandbox: gemcp worker]
      W --> P[(工作区)]
      W --> K[(依赖缓存)]
    end
    W -->|受限出站| I[公网]
```

Compose 启动两个容器，运行同一个 Rust 二进制。同一份 Dockerfile 的 `gateway` 目标构建网关，`sandbox` 目标构建唯一的沙箱镜像，内含 Python、uv、Rust、clang/LLVM 等完整开发工具链。两个容器都没有 Docker 管理权限。

### 协议与进程边界

- 现有 Caddy 终止 HTTPS，保留 Host 和路径。网关通过 Actix Web、`rmcp` 和 `rmcp-actix-web` 提供无状态 Streamable HTTP，处理初始化、通知、工具枚举和调用。
- 网关只接入反代网络，Worker 只接入沙箱网络。两者只共享 `data/run`。网关连接 `/run/gemcp/worker.sock`，每次连接传递一对带长度前缀的 JSON 请求和响应，校验版本、请求 ID 和帧大小（每帧上限 4 MiB）。
- Compose 下由 Worker 返回 `pong`。运行期隔离检查失败时，Worker 取消运行中的任务并停止接收新任务。Worker 不可用或处于隔离状态时，网关报告工具错误。未配置 `GEMCP_WORKER_SOCKET` 时，网关自行响应 `ping`，其余工具仍需 Worker。
- 网关向 Worker 传递工具文本预算（默认 32 KiB），Worker 据此生成结果，未指定时采用自身配置。网关返回前再次限制文本长度，并校验非 `ping` 工具的可选结构化结果是否为 JSON 对象、序列化大小是否[符合预算](tools.md#实现约定)。任务表、并发控制和临时日志由 Worker 管理，网关重启不清空任务。

## 代码组织与命令

| 位置 | 职责 |
| --- | --- |
| `src/main.rs` | 分派 `serve`（默认）、`worker`、`probe-isolation`、`key show`、`key rotate` 和 `healthcheck` |
| `src/gateway/` | HTTP 与 MCP 服务、认证、限速、健康检查、工具注册和 Worker 客户端 |
| `src/gateway/tools.rs` | 定义 11 个工具的参数和标注，转发调用，转换结果和错误 |
| `src/worker/` | Unix 套接字服务、出站隔离探测、请求分派与共享状态 |
| `src/worker/files.rs` | 快照、列表、搜索、分段读取、写入和批量编辑 |
| `src/worker/workspace.rs` | 路径校验、目录遍历、基于文件描述符的访问与原子替换 |
| `src/worker/jobs.rs` | Bash 进程组、任务生命周期、日志续读与淘汰 |
| `src/worker/webfetch.rs` | 公网地址校验、逐跳抓取、字符解码和 HTML 正文提取 |
| `src/worker/tool.rs` | 参数解析、统一错误码和结果封装 |
| `src/protocol.rs` | 内部消息、帧编解码和协议错误 |
| `src/key.rs`、`src/config.rs`、`src/error.rs` | 密钥管理、配置和错误处理 |
| `gemcpctl` | M5 安装器：预检、安装/升级、诊断、备份恢复、保留数据卸载；读取 `manifest.env` 与 `SHA256SUMS` |
| `scripts/package.sh` | 生成 `linux/amd64` 在线与离线发布包及校验文件 |
| `.github/workflows/` | push/PR 的 CI 与 `v*` tag 触发的发布工作流 |
| `tests/scripts/ctl_test.sh` | 用命令桩离线验证 `gemcpctl` 与打包流程 |

## 里程碑

| 阶段 | 状态 | 依据与后续工作 |
| --- | --- | --- |
| M1 接入 | 已完成 | 静态路径密钥、MCP 协议和 `ping` 已实现，协议行为由自动测试覆盖 |
| M2 OAuth | 已放弃 | Gemini 可直接使用带密钥的 URL，单用户部署采用静态路径密钥作为唯一正式认证方式 |
| M3 沙箱 | 已实现 | 双容器、Unix Socket、出站隔离、非 root 与资源限制已实现；网络、权限和重启类验收项需在目标 Docker 主机按[验收清单](acceptance.md)验证 |
| M4 工具 | 已实现 | 文件、命令、任务和网页抓取工具已实现，自动测试覆盖协议与主要边界 |
| M5 发布 | 已实现 | `gemcpctl`、在线/离线发布包与 CI；安装、升级、备份恢复、卸载和打包由离线脚本测试覆盖 |

验收项见[接入与验收](acceptance.md)，开发状态与已知限制见[交接说明](handoff.md)。

## M5 发布与 CI

- `scripts/package.sh` 生成 `gemcp-<版本>-linux-amd64-online.tar.gz` 和 `-offline.tar.gz`，每个包附带 `.sha256` 校验文件。`manifest.env` 固定版本、本地镜像标签与 GHCR 引用；离线包额外包含 `images/gemcp-images.tar`，`gemcpctl` 在 `docker load` 前校验 `SHA256SUMS` 中的镜像条目。
- `gemcpctl` 提供 `check`、`install`、`upgrade`、`doctor`、`info`、`backup`、`restore` 和 `uninstall`：安装重复执行保留 `.env`、`manifest.env` 和 `data/auth`；升级默认先停止 Worker 备份 `data/workspace`；恢复只接受 `workspace/` 下的目录和常规文件，失败时回滚并保留旧工作区；卸载默认保留 `data/`，仅 `--purge --yes` 删除。
- CI 在 push 和 pull request 上运行格式、Clippy、Rust 测试、脚本验证与 `tests/scripts/ctl_test.sh`、网关镜像构建；`v*` tag 触发的发布工作流重新验证后推送两个镜像到 GHCR，并创建附带在线、离线包的 GitHub Release。
- M5 与 CI 代码由 GPT-6.3-Astra 通过 `codex exec` 开发。

## 不在第一版做的事

多用户、独立推理循环、浏览器自动化、本机 Coding CLI 桥接、Web 管理台、任意宿主机执行和模型驱动的容器重置均不属于本版。保留受限的容器内 Bash，不在网关中复制 Shell 语法或维护命令白名单。

## 参考依据

- Google Developer Mode 使用说明与 MCP 服务优化建议。
- Rust MCP SDK（`rmcp`）与 Actix Web 适配库（`rmcp-actix-web`）。
- 静态密钥接入仅参考外部项目的认证行为（提交 `279f665`），独立实现，未复制其 GPL 源码。Gemini 接入按[部署与运维](deployment.md)中的端点与冒烟步骤验证。
