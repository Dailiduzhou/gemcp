# 部署与运维

[首页](../README.md) · [架构](architecture.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

当前使用 [Compose](../deploy/compose.yaml) 手动部署网关和 Worker，复用已有的 Caddy 容器。安装器和发布包见文末 M5 计划。

## 1. 部署前检查

| 条件 | 要求 |
| --- | --- |
| 服务器 | Compose 两个服务均指定 `platform: linux/amd64`。低配参考环境为 2 vCPU、1.7 GiB 内存、已有其他业务。 |
| 容器 | Rootful Docker Engine、Compose v2、Docker 的 iptables 防火墙后端。首版不承诺支持原生 nftables 后端、Rootless、Docker Desktop 或 Podman。 |
| 公网入口 | 已备案域名的独立子域名，例如 `<公网域名>`。A 记录指向 ECS；只有 IPv6 端到端可用时才发布 AAAA 记录。 |
| HTTPS | 现有 Caddy 负责证书和反代。按其签证方式放行必要端口，通常是 80/443。不要对公网开放 Gateway 的 8765。 |
| 权限 | 管理员在宿主机执行安装与网络配置，容器内不授予 Docker 管理权。提前确认防火墙管理工具不会覆盖项目规则。 |

## 2. 构建和传输

在开发机仓库根目录构建两个目标。Dockerfile 在 `build`、`gateway` 和 `sandbox` 阶段均检查 `TARGETARCH`，原生 ARM 构建会报错。在 ARM 开发机上也要指定 `--platform linux/amd64`。唯一的沙箱镜像已包含 Bash、Git、rg、fd、curl、Python、uv、Rust 和 clang/LLVM/lld 等工具。

```bash
docker buildx build --platform linux/amd64 --target gateway -t gemcp-gateway:0.2.0 --load .
docker buildx build --platform linux/amd64 --target sandbox -t gemcp-sandbox:0.2.0 --load .
docker save -o gemcp-images.tar gemcp-gateway:0.2.0 gemcp-sandbox:0.2.0
```

沙箱构建可用 `GEMCP_FROM` 复用同版本网关二进制，用 `CARGO_REGISTRY_MIRROR` 指定稀疏索引。参数示例见[镜像构建说明](../README.md#构建和传输镜像)。

把镜像包和 `deploy/` 下的部署文件传到服务器，保留已有的 `.env` 和 `data/`。在镜像包所在目录执行：

```bash
docker load -i gemcp-images.tar
cd deploy
cp -n .env.example .env
```

## 3. 配置与启动

按 [环境变量示例](../deploy/.env.example) 编辑 `.env`。真实环境信息只保存在服务器本地，密钥不写入 `.env`。

| 变量 | 配置要求 |
| --- | --- |
| `GEMCP_IMAGE`、`GEMCP_SANDBOX_IMAGE` | 与导入的网关、沙箱镜像标签一致 |
| `GEMCP_DOMAIN`、`GEMCP_EDGE_NETWORK` | 公网域名（不含协议、端口或路径）和 Caddy 已接入的 Docker 网络名 |
| `GEMCP_SANDBOX_NETWORK`、`GEMCP_SANDBOX_SUBNET` | 独立网桥网络，网段不得与宿主机内网或其他 Docker 网络重叠 |
| `GEMCP_HOST_PUBLIC_IP` | 宿主机实际公网 IPv4 地址，包括经 NAT 映射的地址 |
| `GEMCP_FORBIDDEN_TARGETS` | 用逗号分隔的 `IP:端口`，覆盖网桥网关、宿主机内网和公网地址、其他网络中已知开放的服务及两处云元数据地址，不支持域名 |
| `GEMCP_WORKER_CONTAINER` | 与实际 Worker 容器名一致，供防火墙检查使用 |
| `GEMCP_MAX_OUTPUT_BYTES` | 网关与 Worker 的工具文本预算，默认 32768 字节，范围 1024–1048576 |
| `GEMCP_MAX_JOBS` | Worker 并发命令数，默认 2，范围 1–8 |
| `GEMCP_WORKER_TIMEOUT_SECS` | 网关调用 Worker 的超时，默认 30 秒，范围 1–300 秒 |
| `GEMCP_COMMAND_WAIT_SECS` | 前台等待上限，默认 5 秒，范围 1–60 秒，实际等待还受网关预算和 20 秒硬上限约束 |
| `GEMCP_COMMAND_TIMEOUT_SECS` | 命令默认期限为 600 秒，范围 1–1800 秒，单次可用 `timeout_secs` 指定 |

以上最后五项均有 Compose 默认值。升级时更新 `compose.yaml`，已有 `.env` 无需新增必填项。

网关从 Worker 调用超时中预留 2 秒用于返回响应。前台最多等待 `min(GEMCP_COMMAND_WAIT_SECS, max(0, GEMCP_WORKER_TIMEOUT_SECS - 2), 20)` 秒。等待用尽时，未结束的命令返回任务 ID 并继续运行，执行期限仍由命令超时控制。

在 `deploy/` 下先创建目录、容器和网络，核对并应用出站规则后再启动。

```bash
sudo install -d -o 10001 -g 10001 -m 0700 data/auth data/run
sudo install -d -o 10001 -g 10001 -m 0755 data/workspace data/cache
docker compose create
sudo ./firewall.sh show
sudo ./firewall.sh apply && docker compose up -d
sudo ./firewall.sh check
sudo ./firewall.sh install-unit
```

[防火墙脚本](../deploy/firewall.sh) 的 `check` 核对规则并在 Worker 内执行 `gemcp probe-isolation`。检查失败时先排查规则和探测目标，重建网络后重新应用并检查规则。`install-unit` 启用 `gemcp-firewall.service`，用于开机时在 Docker 启动后重建规则。2026-12-20 在真实主机验证了 Docker 守护进程重启和整机重启：规则在 Docker 启动后由 `gemcp-firewall.service` 应用，Worker 在规则生效前拒绝启动，规则恢复后自动恢复。

## 4. 复用 Caddy 并接入 Gemini

将 [Caddy 站点示例](../deploy/Caddyfile.example) 的域名换成配置的公网域名，备份并合并到现有配置，验证后重载。保留 Host 和完整路径，网关只在反代网络提供 HTTP 服务，不发布宿主机端口。反代配置可能在后续发布时被覆盖，发布后需复查站点。

关闭该站点的访问日志，先用无效路径检查反代、网关和监控的日志，留意上游错误可能泄露 URI。在受控终端的 `deploy/` 下执行 `docker compose exec gateway gemcp key show` 获取端点。**完整 URL 是凭据**，勿写入命令历史。

在装有 curl 和 jq 的外部测试机上，从仓库根目录用 Bash 运行[冒烟脚本](../scripts/mcp-smoke.sh)，在隐藏输入时粘贴端点：

```bash
read -rs -p 'MCP URL: ' endpoint
printf '\n'
scripts/mcp-smoke.sh "$endpoint"
unset endpoint
```

六步冒烟依次检查 `initialize`、`notifications/initialized`（202）、`tools/list`（核对 11 个名称）、`ping`（`pong`）、`tools/call-list-files`（调用 `list_files`，参数 `{"limit":1}`）和错误密钥（401）。第五步可发现只支持 `ping` 的旧 Worker。

全部通过后，在 Gemini Developer Mode 创建连接，填写 `https://<公网域名>/mcp/<key>`，实际调用 `ping` 并对照[验收记录](acceptance.md)。

## 5. 日常运维与资源限制

- `docker compose exec gateway gemcp key rotate` 打印新端点，旧地址立即失效，需同步更新 Gemini 连接。
- `docker compose exec gateway gemcp healthcheck` 只检查网关。用 `docker compose logs gateway worker` 排查错误，用公网冒烟验证 Worker 应答。
- 升级前备份 `data/workspace`，单独保护 `data/auth`。同时更新两项镜像标签，执行 `docker compose up -d` 后复查隔离和公网端点。`data/cache` 可重建，`data/run` 只用于共享套接字。

| 项目 | Gateway | Sandbox |
| --- | ---: | ---: |
| CPU | 0.5 核 | 1.5 核 |
| 内存上限 | 128 MiB | 384 MiB |
| 内存与 Swap 合计上限 | 128 MiB | 1280 MiB |
| PID 上限 | 64 | 256 |
| `/tmp` tmpfs | — | `192m` |

以上为 Compose 默认上限。实际可用 Swap 取决于宿主机。

**Cargo 依赖拉取超时已通过镜像源解决。** 构建参数 `CARGO_REGISTRY_MIRROR` 写入镜像环境变量 `GEMCP_CARGO_MIRROR`。[入口脚本](../docker/sandbox-entrypoint.sh) 在配置缺失时生成 `/cache/cargo/config.toml`，不会覆盖缓存中已有的配置。本地沙箱已核对生成内容，真实服务器的 Worker 已通过 rsproxy 执行 `cargo add serde_json@1 && cargo fetch`。uv 0.14 可用，使用国内 PyPI 镜像更快。

## 6. M5 发布计划（未实现）

- 在线包计划由 `gemcpctl` 按清单拉取同版本的网关和沙箱镜像。离线包计划附带镜像和校验清单，校验后用 `docker load` 导入，安装时不访问镜像仓库。
- 计划提供 `check`、`install`、`doctor` 和 `info`，覆盖预检、幂等安装、隔离诊断和接入说明。管理员仍负责合并 Caddy 配置。
- CI 和发布验收将覆盖升级、重建、工作区备份与恢复、保留数据卸载。恢复前停止 Worker，备份当前工作区并检查归档路径和文件类型。
