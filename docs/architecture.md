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
- 网关只接入反代网络，Worker 只接入沙箱网络。两者只共享 `data/run`。网关连接 `/run/gemcp/worker.sock`，每次连接传递一对带长度前缀的 JSON 请求和响应，校验版本、请求 ID 和帧大小。
- Compose 下由 Worker 返回 `pong`。Worker 不可用或处于隔离状态时，网关报告工具错误。未配置 `GEMCP_WORKER_SOCKET` 时，网关自行响应 `ping`，其余工具仍需 Worker。
- 网关向 Worker 传递工具文本预算（默认 32 KiB），Worker 据此生成结果，未指定时采用自身配置。网关返回前再次限制文本长度。任务表、并发控制和临时日志由 Worker 管理，网关重启不清空任务。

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

## 里程碑

| 阶段 | 状态 | 依据与后续工作 |
| --- | --- | --- |
| M1 接入 | 已完成 | 2026-12-19 本地协议、公网 HTTPS 和 Gemini Web 实际调用均通过 |
| M2 OAuth | 已放弃 | M1 证实 Gemini 可直接使用带密钥的 URL，单用户部署长期采用静态路径密钥作为唯一正式认证方式 |
| M3 沙箱 | 已实现，重启验收部分通过 | 真实 Docker 主机已验证网络、权限、运行期隔离与容器重启，待维护窗口验证 Docker 守护进程重启和整机重启 |
| M4 工具 | 已实现并验证 | 2026-12-19 自动测试、宿主机端到端、本地双容器及真实服务器公网 HTTPS 验证通过 |
| M5 发布 | 未开始 | [安装器和发布包](deployment.md)、CI、升级与恢复演练 |

各项证据见[接入与验收](acceptance.md)和[交接说明](handoff.md)。

## 不在第一版做的事

多用户、独立推理循环、浏览器自动化、本机 Coding CLI 桥接、Web 管理台、任意宿主机执行和模型驱动的容器重置均不属于本版。保留受限的容器内 Bash，不在网关中复制 Shell 语法或维护命令白名单。

## 参考依据

- [Google Developer Mode 使用说明](https://developers.google.com/connected-apps/mcp/dev-mode/usage) 与 [Google MCP 服务优化建议](https://developers.google.com/connected-apps/mcp/server-optimization)。
- [Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) 与 [Actix Web 适配库](https://docs.rs/rmcp-actix-web/)。
- [GemLatch 认证实现](https://github.com/DicSeek/gemlatch/blob/279f665f2c7b060e3a141328f3a2194794708e7a/src/main/auth.rs) 是静态密钥接入的行为参考，不是 OAuth 实现，也不是 Gemini 兼容性证明。独立实现，不复制其 GPL 源码。
