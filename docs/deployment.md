# 部署与运维

[首页](../README.md) · [架构](architecture.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

**这是正式版发布包的使用设计，不是现有安装脚本。** M1 只有 Gateway，请按 [M1 验收步骤](acceptance.md) 验证，不需要创建沙箱、安装出站规则或配置 OAuth。

## 1. 部署前检查

| 条件 | 要求 |
| --- | --- |
| 服务器 | 优先 Linux amd64，ARM64 待构建与实测。低配参考环境为 2 vCPU、1.7 GiB 内存、已有其他业务。 |
| 容器 | Rootful Docker Engine、Compose v2、Docker 的 iptables 防火墙后端。首版不承诺支持原生 nftables 后端、Rootless、Docker Desktop 或 Podman。 |
| 公网入口 | 已备案域名的独立子域名，例如 `mcp.example.com`。A 记录指向 ECS；只有 IPv6 端到端可用时才发布 AAAA 记录。 |
| HTTPS | 现有 Caddy 负责证书和反代。按其签证方式放行必要端口，通常是 80/443。不要对公网开放 Gateway 的 8765。 |
| 权限 | 管理员在宿主机执行安装与网络配置，容器内不授予 Docker 管理权。提前确认防火墙管理工具不会覆盖项目规则。 |

镜像在开发机或 CI 构建，服务器不需要安装 Rust、Python、Node.js 或独立数据库。离线包不包含 Docker Engine、Compose、Caddy 或系统解压工具。

## 2. 获取发布包

- **在线**：解压 `gemcp-deploy.tar.gz`。安装器按发行清单拉取相同版本的 Gateway 和沙箱镜像。
- **离线**：在可联网设备获取 `gemcp-offline-linux-amd64.tar.zst`，核对发布方提供的校验值后上传服务器。解压后安装器校验内附 `SHA256SUMS`，通过 `docker load` 导入镜像，不再访问镜像仓库。离线指安装过程，不代表 Gemini 能离线访问服务。

两种包共用 `compose.yaml`、`.env.example`、`Caddyfile.example` 和 `gemcpctl`。默认使用含 Rust、Go、Node.js、C/C++ 的 `sandbox-dev` 镜像；只需 Bash、Git、rg、fd、curl、Python 等基础工具时，可以切换到同版本 `sandbox` 镜像。

## 3. 初始化

在解压目录中复制 `.env.example` 为 `.env`。首次安装只需填写域名，不含协议和路径：

```dotenv
GEMCP_DOMAIN=mcp.example.com
```

其他参数采用默认值。`.env` 是用户配置入口，认证密钥、密码和令牌不写在这里。

| 变量 | 正式版默认值 | 含义 |
| --- | --- | --- |
| `GEMCP_AUTH_MODE` | `oauth` | 仅在兼容性验证通过后提供显式的 `key` 模式 |
| `GEMCP_PORT` | `8765` | 网关内部 HTTP 端口，不是公网端口 |
| `GEMCP_LOG_LEVEL` | `info` | 调试日志也不能记录凭据或原始工具内容 |
| `GEMCP_SANDBOX_IMAGE` | 发布清单中的 `sandbox-dev` | 必须与网关内部协议兼容 |
| `GEMCP_SANDBOX_MEMORY` | `384m` | 沙箱物理内存上限 |
| `GEMCP_SANDBOX_CPUS` | `1.5` | 沙箱 CPU 配额 |
| `GEMCP_MAX_JOBS` | `2` | 并发运行的命令总数，含前台与后台 |
| `GEMCP_COMMAND_WAIT_SECS` | `5` | 等待同步完成的时间，不是杀进程的期限 |
| `GEMCP_COMMAND_TIMEOUT_SECS` | `600` | 默认命令运行期限，单任务最多 1800 秒 |
| `GEMCP_MAX_OUTPUT_BYTES` | `32768` | 每次工具调用返回内容的默认字节预算 |

```bash
sudo ./gemcpctl check
sudo ./gemcpctl install
```

`check` 只检查架构、依赖、端口、磁盘、内存、Swap、网络冲突和防火墙能力。`install` 初始化目录权限和凭据，准备镜像，展示待添加的网络规则，经确认后安装规则和恢复机制，通过隔离检查后才启动沙箱。重复执行不得覆盖凭据、工作区或其他业务配置。

**不要用直接执行 `docker compose up -d` 代替首次安装。** Compose 只负责容器编排，不能保证宿主机出站规则已就绪。

## 4. 复用 Caddy

安装器根据目标网络生成配置示例。管理员检查并合并到现有 Caddy 配置中，验证通过后热重载。两种方式选一：

**Caddy 在宿主机上**：仅发布到宿主机回环地址 `127.0.0.1:8765`。

```caddyfile
mcp.example.com {
    reverse_proxy 127.0.0.1:8765
}
```

**Caddy 在容器中**：将 Caddy 和 Gateway 接入同一个专用反代网络，为网关配置网络别名 `gemcp-gateway`，不向宿主机发布 Gateway 端口。不要把 Worker 加入该网络。

```caddyfile
mcp.example.com {
    reverse_proxy gemcp-gateway:8765
}
```

容器内 `127.0.0.1` 指向容器自身。不要硬编码 `172.18.0.1` 等网桥地址。反代整个子域名，保留 Host 和路径，包括 `/.well-known/` 与授权路由。启用 Key 测试前，先确保 Caddy、上游代理与监控不会记录含密钥的路径。OAuth 模式也要排除授权码和查询参数。

## 5. 接入 Gemini

```bash
sudo ./gemcpctl doctor
sudo ./gemcpctl info
```

默认输出健康状态、公开端点和接入说明，不打印密钥。按明确的本机交互提示单独获取所需凭据。打开 [Gemini Developer Mode](https://gemini.google.com/devmode)，创建连接，填写 `https://mcp.example.com/mcp`。优先手工配置预注册客户端，在自己的授权页上批准。预注册客户端凭据不是 Bearer Token。

如果 Gemini 要求动态注册，不要临时关闭认证。保留脱敏错误信息，按 [认证验收](acceptance.md) 判定是否需要 DCR。

## 6. 数据与常用操作

```text
发布目录/
├── .env                 用户设置，无凭据
├── compose.yaml
├── gemcpctl
└── data/
    ├── auth/            仅 Gateway 可见的认证数据
    ├── workspace/       沙箱 /workspace
    ├── cache/           沙箱 /cache，可重建
    └── backups/         仅宿主机管理员可见
```

独立运行时卷只用于 `/run/gemcp/worker.sock`，不保存凭据或工作区。默认工作区备份不含认证数据库；灾难恢复需要另行安全备份认证数据，或重置凭据后重新授权。

| `gemcpctl` 子命令 | 作用 |
| --- | --- |
| `check` / `install` / `doctor` | 环境预检、安装、端到端诊断 |
| `start` / `stop` / `restart` / `status` / `logs` | 运行管理与脱敏日志 |
| `info` / `rotate-key` / `reset-password` / `revoke` | 查看接入方式、轮换密钥、重设口令、撤销授权 |
| `shell` / `reset` | 以普通用户进入沙箱，或重建沙箱并保留工作区和缓存 |
| `backup` / `backups` / `restore <backup-id>` | 备份、列出备份、按 ID 恢复工作区 |
| `upgrade` / `uninstall` | 更新或卸载，默认保留所有持久化数据 |

升级前备份工作区，记录当前镜像与数据版本。升级时使用同一版本的 Gateway 和 Worker，重跑 `doctor`。恢复时先停止 Worker，自动备份当前工作区，检查归档路径与文件类型后再恢复。重建沙箱不会清除持久缓存，发生可疑修改时应单独清理缓存。

## 7. 初始资源预算

| 项目 | Gateway | Sandbox |
| --- | ---: | ---: |
| CPU | 0.5 核 | 1.5 核 |
| 内存上限 | 128 MiB | 384 MiB |
| 内存与 Swap 合计上限 | 128 MiB | 1280 MiB |
| PID 上限 | 64 | 256 |

这些是待实测的限制，不是常驻用量或性能承诺。主机没有可用 Swap 时，合计上限不会凭空增加可用内存。沙箱默认 `CARGO_BUILD_JOBS=1`、`GOMAXPROCS=2`。若出现 OOM，先检查宿主机余量、并发任务和编译规模，不要直接移除限制。容器日志应轮转，磁盘容量检查必须覆盖工作区、缓存、任务日志和备份。
