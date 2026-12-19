# 架构与实施顺序

[首页](../README.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

这是一份目标设计。先用最小服务验证 Gemini 接入，再引入能执行代码的沙箱。不要把完整架构作为 M1 的前置条件。

## 两条调用链

**M1：** Gemini Web → 公网 HTTPS → 现有 Caddy → Gateway（临时 Key 认证，只有 `ping`）。

**正式版：**

```mermaid
flowchart LR
    G[Gemini Web] -->|HTTPS 443| C[Caddy]
    subgraph ECS[Linux ECS]
      C -->|内部 HTTP| A[Gateway: gemcp serve]
      A -->|仅网关可读写| D[(认证数据)]
      A -->|Unix socket| W[Sandbox: gemcp worker]
      W --> P[(工作区)]
      W --> K[(依赖缓存)]
    end
    W -->|受限出站| I[公网]
```

同一 Rust 二进制以两种模式启动，使用两个镜像和两个权限域。服务没有 Docker 管理权限，只有宿主机上的管理员能部署或重建沙箱。

| 组件 | 职责 | 不负责 |
| --- | --- | --- |
| Caddy | HTTPS、证书续期、整站反代 | 执行工具、保存认证数据库 |
| `gemcp serve` | Actix Web、认证、请求限制、MCP 协议、结果格式化 | 访问工作区、启动 Shell、调用 Docker |
| `gemcp worker` | 文件操作、进程组、任务日志、网页抓取 | 监听公网、持有 OAuth 凭据、管理容器 |
| `gemcpctl` | 宿主机上的安装、检查、备份及 Compose 管理 | 常驻 Web 后台、远程管理 API |

### 协议与进程边界

- **HTTP**：以 Actix Web 为唯一 HTTP 框架。优先用官方 `rmcp` 和第三方 `rmcp-actix-web` 适配层，M1 先验证依赖版本、工作线程、路由与请求体兼容性，再提交锁文件。不为适配启动第二套 HTTP 服务。
- **MCP**：单端点 Streamable HTTP，无状态会话，优先普通 JSON 响应。支持初始化、通知、工具枚举和调用。第一版不提供旧版 SSE 传输、长期事件流、Resources、Prompts 或 Sampling。MCP 无状态不代表 OAuth 授权、工作区或任务没有状态。
- **内部通信**：Gateway 是客户端，Worker 只在 `/run/gemcp/worker.sock` 监听。共享专用运行时卷，不共享 TCP 网络、工作区或认证目录。消息有版本、请求 ID、明确的操作类型和大小限制；超时或协议不匹配时返回可诊断错误，不回退到宿主机执行。
- **故障语义**：Worker 返回值视为不可信输入。网关不能根据响应执行本地命令或打开任意路径。断线时不得自动重试写入、命令启动等非幂等操作。长任务由 Worker 管理，HTTP 断开不等于任务取消。

## 代码组织目标

一个 Cargo Package、一个二进制。`src/gateway/` 管理 MCP 与认证，`src/worker/` 管理沙箱操作，`src/protocol/` 只定义内部消息。配置和错误处理放在公共模块。`tests/` 放协议与集成测试，`deploy/` 放镜像、Compose、Caddy 示例和管理脚本。按里程碑增加文件，不预建空模块。

正式版二进制子命令为 `serve`、`worker`、`info`、`check` 和 `--version`。日常运维使用 `gemcpctl`。不要求在低配 ECS 上编译 Rust。

## 里程碑与完成条件

| 阶段 | 交付范围 | 进入下一阶段前要有的证据 |
| --- | --- | --- |
| M1 接入 | Key 原型、`ping`、容器与反代示例、协议测试 | Gemini 发现工具并返回 `pong`，或记录明确的认证阻塞，转入仅含 `ping` 的 OAuth 接入验证 |
| M2 认证 | 单用户 OAuth、PKCE、SQLite、刷新与撤销；按实测决定 DCR | Gemini 已完成授权和工具调用；错误凭据、重放和撤销测试通过 |
| M3 沙箱 | 双容器、Unix Socket、网络规则、非 root、资源限制及持久化 | 真实 Docker 主机上的隔离与重启检查通过，不开放未隔离的 Shell |
| M4 工具 | [10 个工具](tools.md)、异步任务、输出上限 | 文件冲突、越界、任务取消、输出截断和抓取边界测试通过 |
| M5 发布 | `gemcpctl`、预构建镜像、在线和离线包、CI | 在干净主机上完成安装、升级、恢复和卸载演练 |

## 不在第一版做的事

多用户、独立推理循环、浏览器自动化、本机 Coding CLI 桥接、Web 管理台、任意宿主机执行和模型驱动的容器重置均不属于本版。保留受限的容器内 Bash，不在网关中复制 Shell 语法或维护命令白名单。

## 参考依据

- [Google Developer Mode 使用说明](https://developers.google.com/connected-apps/mcp/dev-mode/usage) 与 [Google MCP 服务优化建议](https://developers.google.com/connected-apps/mcp/server-optimization)。
- [Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) 与 [Actix Web 适配库](https://docs.rs/rmcp-actix-web/)。
- [GemLatch 认证实现](https://github.com/DicSeek/gemlatch/blob/279f665f2c7b060e3a141328f3a2194794708e7a/src/main/auth.rs) 是静态密钥接入的行为参考，不是 OAuth 实现，也不是 Gemini 兼容性证明。独立实现，不复制其 GPL 源码。
