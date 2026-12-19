# 交接说明：开发与验证状态

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

更新于 2026-12-19。本文记录当前代码、服务器部署和验证的实际状态，以及尚未完成的工作。设计文档中与本文冲突的地方，以本文记录的决策为准，但设计文档本身尚未按这些决策修订。

本文不记录真实域名、IP、服务器别名或其他业务系统的名称，这些只保存在目标服务器本地的配置中。

## 当前状态一览

| 项目 | 状态 |
| --- | --- |
| M1 接入（Key 认证、`ping`） | 已实现，已通过 Gemini 网页端实测 |
| 原 M2 OAuth 授权服务器 | **已放弃**，静态测试密钥即为正式认证方式 |
| M3 沙箱（双容器、Unix Socket、出站隔离、非 root、资源限制） | 已实现，已在真实 Docker 主机上通过验收 |
| M3 的 Docker 守护进程重启和整机重启验收 | **未执行**，会影响同机其他业务，需要维护窗口 |
| M4 的 10 个工具 | **未开始**，内部协议和 Worker 进程已就绪 |
| M5 发布（`gemcpctl`、离线包、CI） | 未开始 |
| 分支 `feat/sandbox-cargo-mirror` | 开发中，**未经构建和运行验证** |

## 分支与提交

| 分支 | 内容 | 验证状态 |
| --- | --- | --- |
| `main` | 网关、Worker、内部协议、隔离自检、部署文件、冒烟脚本、本文档 | 全部验证通过，详见下文 |
| `feat/sandbox-cargo-mirror` | 沙箱镜像的 cargo 镜像源自动配置、镜像源构建参数、复用预编译二进制 | **未构建、未运行** |

提交哈希以 `git log` 为准：`main` 的历史曾被重写以移除敏感信息，旧提交不应再被引用。`feat/sandbox-cargo-mirror` 只在本地，没有推送到 `origin`。

## 已验证的内容（`main`）

### 代码质量

- `cargo fmt --check`、`cargo clippy --offline --all-targets -- -D warnings` 通过。
- `cargo test --offline` 共 63 项测试全部通过，在宿主机上运行时走的是真实 TCP 和 Unix socket 路径，包括双 worker 并发、Worker 隔离失败拒绝启动、隔离与恢复、SIGTERM 退出。
- 用 release 二进制做过端到端手工验证：初始化、`notifications/initialized` 返回 202 空体、`tools/list` 只列出 `ping`、`ping` 返回 `pong`、错误密钥 401、尾斜杠 404 且不跳转、错误 Host 403、坏 JSON 400 后服务存活、密钥轮换立即生效、日志中不出现密钥。

### M1 接入

- Gemini 网页端于 2026-12-19 真实调用了 `ping`，网关日志记录了 `tool_called name=ping`，此前没有任何 `key rejected`。
- 公网 HTTPS 入口为 `https://<公网域名>/mcp/<key>`，由服务器上现有的 Caddy 反代，证书由 Let's Encrypt 签发并校验通过。

### M3 沙箱（真实 Docker 主机）

| 验收项 | 结果 |
| --- | --- |
| M3 网络 | 从 Worker 容器内探测 9 个禁止目标全部被阻断：宿主机各网桥网关和内网 IP 的 22 端口、公网 IP 的 22 和 443 端口、阿里云元数据 `100.100.100.200:80`、链路本地元数据、反代容器。公网访问正常（镜像站和 PyPI 返回 200），DNS 正常。容器内 IPv6 地址数为 0，v6 连接被阻断 |
| M3 重启 | 正常重启后 Worker 恢复并返回 `pong`。移除防火墙规则后重启，Worker 自检列出 7 个可达目标并以 exit 1 拒绝启动，由 compose 反复重启直到规则恢复；期间网关返回 `sandbox unavailable`，不会伪造 `pong`。规则重新应用后 Worker 自动恢复 |
| M3 运行期隔离 | Worker 运行中移除规则，30 秒内进入隔离状态并拒绝包括 `ping` 在内的请求；重新应用规则后 30 秒内自动恢复，进程不中断 |
| M3 权限 | Worker 以 uid 10001 运行，丢弃全部 Capability，开启 `no-new-privileges`，根文件系统只读，pids 256、内存 384 MiB、内存加 Swap 1280 MiB、CPU 1.5 核。只挂载 `data/workspace`、`data/cache`、`data/run`，只接入沙箱网络，没有 Docker socket，访问不到密钥目录，环境变量中没有密钥。网关只挂载 `data/auth` 和 `data/run`，看不到工作区，只接入反代所在的网络，没有发布任何端口，宿主机 8765 端口未监听 |
| 公网端到端 | 从外网运行 `scripts/mcp-smoke.sh` 五步全部通过，`ping` 由 Worker 应答。网关、反代、Worker 日志中密钥出现次数均为 0 |
| 对同机业务的影响 | 部署前后同机现有业务栈的三个站点 HTTP 状态一致，其 12 个容器全程保持 Up |

### 沙箱镜像内容

`gemcp-sandbox:0.2.0` 包含 Bash、Git、rg、fd、curl、Python 3.11（含 venv 和 pip）、Rust 1.100（含 clippy、rustfmt）、clang/LLVM/lld 14、libclang 和 uv 0.14。Rust 默认用 clang 加 lld 链接，已在容器内用 cargo 编译并运行 hello world 验证。uv 已在容器内创建虚拟环境并安装 PyPI 包验证。

## 未验证的内容（分支 `feat/sandbox-cargo-mirror`）

**已知问题：** 目标服务器访问 crates.io 的索引和下载域名超时，沙箱内 `cargo add` 或拉取任何依赖都会失败，只有不依赖外部 crate 的项目能编译。国内的 Rust 镜像站从服务器可达。`uv` 访问 PyPI 正常，国内的 PyPI 镜像更快。

分支上的改动用于解决这个问题：

- 入口脚本 `docker/sandbox-entrypoint.sh` 在首次启动时把 cargo 稀疏镜像源写入 `/cache/cargo/config.toml`，已有文件不会覆盖。镜像地址由构建参数 `CARGO_REGISTRY_MIRROR` 写入环境变量 `GEMCP_CARGO_MIRROR`。
- 新增构建参数 `RUSTUP_DIST_SERVER`、`RUSTUP_UPDATE_ROOT`、`PIP_INDEX_URL`，并把 uv 改为通过 pip 安装。
- 新增构建参数 `GEMCP_FROM`，可以直接复用已加载的 gateway 镜像中的二进制，避免每次改 Worker 都要重传约 545 MB 的沙箱镜像。
- apt 换源同时兼容 `sources.list` 和 deb822 两种布局。

**这些改动一次都没有构建成功过。** 在服务器上的构建因旧版基础镜像使用 `sources.list` 布局而失败，随后的本地重建被中断。验证步骤：

1. 本地构建：`docker buildx build --platform linux/amd64 --target sandbox --build-arg DEBIAN_MIRROR=<Debian 镜像源> --build-arg CARGO_REGISTRY_MIRROR=<cargo 稀疏镜像源> -t gemcp-sandbox:0.2.0 --load .`
2. 本地验证：在容器内检查 `/cache/cargo/config.toml` 是否生成，然后执行 `cargo add serde_json@1 && cargo build --release`。
3. 用 `docker save <镜像> | gzip -1 | <ssh 客户端> <服务器别名> 'gunzip | docker load'` 传输镜像，上传带宽约 1.2 MB/s，需要约 8 分钟。
4. 服务器上执行 `cd /opt/gemcp/deploy && docker compose up -d`，然后重复上文的隔离探测和公网冒烟测试。

## 服务器现状

| 项目 | 位置或状态 |
| --- | --- |
| 部署目录 | `/opt/gemcp/deploy`，包含 `compose.yaml`、`firewall.sh`、`.env`。真实域名、公网 IP、网络名和禁止目标列表都在 `.env` 中 |
| 数据目录 | `data/auth`（密钥，0700）、`data/run`（socket，0700）、`data/workspace`、`data/cache`（0755），属主均为 uid 10001 |
| 容器 | `gemcp-gateway-1` 接在反代所在的现有 Docker 网络，别名 `gemcp-gateway`；`gemcp-worker-1` 在独立的沙箱网络（172.31.100.0/24） |
| 防火墙 | `INPUT` 首条和 `DOCKER-USER` 首条各有一条以沙箱子网为源、带 `gemcp-sandbox` 标记的规则，专用链为 `GEMCP-SBX`。`gemcp-firewall.service` 已启用，开机后在 Docker 启动之后重新应用规则 |
| 反代 | 站点块追加在现有业务栈发布目录下 Caddyfile 的末尾，完整路径只记录在服务器本地，原文件备份在 `/opt/gemcp/backup/` |
| 构建上下文 | `/opt/gemcp/build` 是分支版本 Dockerfile 的副本，仅供在服务器上构建使用 |

常用操作：

```bash
cd /opt/gemcp/deploy
docker exec gemcp-gateway-1 gemcp key show     # 打印带密钥的端点 URL
docker exec gemcp-gateway-1 gemcp key rotate   # 轮换密钥，立即生效
sudo ./firewall.sh check                       # 核对规则并在 Worker 内探测
docker compose logs gateway worker
```

## 需要注意的事项

- **反代配置会被覆盖。** 站点块所在的 Caddyfile 属于现有业务栈的发布目录，下次该系统发布会覆盖它，届时需要重新追加站点块并重载反代。长期方案是在现有业务栈的仓库中增加 `import`，挂载独立配置。
- **Docker 守护进程重启和整机重启没有验证。** 这两项会影响同机的其他业务，需要维护窗口。开机后的规则恢复依赖 `gemcp-firewall.service`；若规则未生效，Worker 会拒绝启动，网关返回 `sandbox unavailable`。
- **设计文档尚未修订。** [架构](architecture.md)、[部署](deployment.md)、[安全](security.md) 和 [验收](acceptance.md) 仍以 OAuth 为默认认证，并区分 `sandbox` 和 `sandbox-dev` 两个镜像。实际决策是只使用静态密钥，沙箱镜像已包含完整开发工具链。验收文档中的 M1 和 M3 结果尚未回填到勾选项。
- **密钥即凭据。** 端点 URL 不要粘贴到聊天、工单或截图中。网关只记录工具名和被拒绝请求的客户端地址，不记录路径。反代在上游出错时可能把请求 URI 写入错误日志，目前未观察到这种情况。
- **仓库中不保留环境信息。** 真实域名、IP、服务器别名、其他业务系统的名称和路径只保存在服务器本地；向仓库添加内容前先检查。
- **开发环境。** 镜像在 Apple Silicon 上交叉编译，apt 阶段不能使用 https 镜像源，因为基础镜像没有证书。官方 Debian 源不稳定时使用 `--build-arg DEBIAN_MIRROR`。本机 shell 若设置了代理，访问本地服务需加 `curl --noproxy '*'`。Codex 的沙箱禁止绑定端口，测试需要在宿主机重跑。

## 后续工作

1. 构建并验证分支 `feat/sandbox-cargo-mirror`，通过后合并到 `main` 并重新部署沙箱镜像。
2. 更新设计文档，使其与静态密钥认证和单一沙箱镜像的决策一致，并回填 M1 和 M3 的验收结果。
3. 安排维护窗口，补做 Docker 守护进程重启和整机重启验收。
4. 开始 M4：在现有内部协议上实现 [10 个工具](tools.md)、异步任务和输出上限。
