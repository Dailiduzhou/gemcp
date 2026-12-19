# gemcp

让 Gemini 网页版通过远程 MCP 在自己的 Linux 服务器上读写项目、编译和测试。模型推理留在 Gemini Web，服务器只运行 Rust 网关和隔离的 Docker 开发沙箱，不需要另配模型 API Key。

**M3 已实现 Worker 和网络隔离自检。** 当前版本有意不实现 OAuth，使用 URL 路径中的静态测试密钥认证。该认证方式已于 2026-12-19 在 Gemini Web 验证通过。

目前只开放 `ping` 工具，尚不支持文件访问或命令执行。在 [Compose 部署](deploy/compose.yaml)中，网关通过 Unix 套接字 `/run/gemcp/worker.sock` 将 `ping` 转给 Worker，由 Worker 返回 `pong`。两个容器只共享 `data/run`。只有网关能访问 `data/auth`，只有 Worker 挂载工作区和缓存。

## 运行网关与沙箱

### 构建和传输镜像

在开发机的仓库根目录构建两个 Linux amd64 镜像。Apple Silicon 上使用交叉编译，默认构建目标为网关。

```bash
docker buildx build --platform linux/amd64 -t gemcp-gateway:0.2.0 --load .
docker buildx build --platform linux/amd64 --target sandbox -t gemcp-sandbox:0.2.0 --load .
docker save -o gemcp-images.tar gemcp-gateway:0.2.0 gemcp-sandbox:0.2.0
```

沙箱镜像自带 Bash、Git、rg、fd、curl、Python 3、Rust（含 clippy、rustfmt）、clang/LLVM/lld 14、libclang 和 uv；Rust 默认用 clang + lld 链接，cargo 与 uv 的缓存写入可重建的 `data/cache`。Debian 官方源不稳定时加 `--build-arg DEBIAN_MIRROR=http://mirrors.tuna.tsinghua.edu.cn/debian`，构建完成后镜像内的 apt 源会恢复默认。服务器访问 crates.io 不通时，加 `--build-arg CARGO_REGISTRY_MIRROR=<cargo 稀疏镜像源>`，沙箱首次启动会把镜像源写入 `/cache/cargo/config.toml`；已有该文件时不会被覆盖。

### 配置服务器

将镜像包传到服务器的仓库根目录。以下步骤适用于使用 iptables 后端的 Docker Engine 和已有的 Caddy 容器。首次部署时执行以下命令，升级时保留原有 `.env`。

```bash
docker load -i gemcp-images.tar
cd deploy && cp .env.example .env
```

编辑 `.env`，核对镜像标签和 Caddy 所在的 `GEMCP_EDGE_NETWORK`。确认沙箱网段与 VPC 和其他 Docker 网络没有重叠，并填写以下三项。

- `GEMCP_DOMAIN` 填公网域名，不带协议、端口或路径。
- `GEMCP_HOST_PUBLIC_IP` 填宿主机实际公网 IP，即使通过 NAT 映射也要填写，以阻断公网地址回流。
- `GEMCP_FORBIDDEN_TARGETS` 填逗号分隔的 `IP:端口`，不支持域名。保留示例中的网桥网关和云元数据地址，按实际网络调整，并补充宿主机内网地址（如 `<宿主机内网IP>:22`）、实际公网 IP 的 443 端口和其他容器网络中已知开放的服务端口。

### 启动并验证隔离

在 `deploy/` 下先创建容器和网络，供防火墙脚本读取网桥信息。检查规则并成功应用后再启动服务。脚本只管理带 `gemcp-sandbox` 标记的规则和项目专用链 `GEMCP-SBX`。

```bash
sudo install -d -o 10001 -g 10001 -m 0700 data/auth data/run
sudo install -d -o 10001 -g 10001 -m 0755 data/workspace data/cache
docker compose create
sudo ./firewall.sh show          # 查看具体的 iptables 规则
sudo ./firewall.sh apply && docker compose up -d
sudo ./firewall.sh check         # 核对规则并在 Worker 容器内运行隔离探测
sudo ./firewall.sh install-unit  # 开机后自动重新应用规则
```

**任一禁止目标能建立 TCP 连接时，Worker 会拒绝启动。** 运行期间默认每 30 秒复查一次，发现目标可达就进入隔离状态，拒绝包括 `ping` 在内的请求。后续检查通过后自动恢复。重建沙箱网络后需重新应用并检查防火墙规则。

### 验证公网端点

将 [Caddy 示例](deploy/Caddyfile.example) 的域名改为实际域名，合并到现有配置，验证后重载。网关不发布宿主机端口。先用无效路径确认日志不会记录密钥，再在 `deploy/` 下用 `docker compose exec gateway gemcp key show` 查看端点。

在装有 curl 和 jq 的外部测试机上，从仓库根目录运行以下示例，确认 Worker 返回 `pong`。完整 URL 是凭据，避免把真实密钥写入命令历史。

```bash
scripts/mcp-smoke.sh 'https://mcp.example.com/mcp/<key>'
```

## 仅在本地测试网关

不设置 `GEMCP_WORKER_SOCKET` 时，网关直接响应 `ping`。在仓库根目录运行，保持服务运行，在另一个终端查看端点。

```bash
cargo test --offline
GEMCP_DOMAIN=127.0.0.1 cargo run --offline -- serve
cargo run --offline -- key show
```

## 正式版的部署目标（尚未实现）

准备一台 Linux 服务器、Docker Engine 和 Compose v2，将已有备案域名的独立子域名指向服务器，复用 Caddy 提供 HTTPS。解压发布包后：

```bash
cp .env.example .env
# 设置 GEMCP_DOMAIN=mcp.example.com
sudo ./gemcpctl check
sudo ./gemcpctl install
```

检查并应用生成的 Caddy 配置，再运行 `sudo ./gemcpctl doctor` 和 `sudo ./gemcpctl info`。认证沿用 URL 路径中的静态测试密钥，Gemini 端点为 `https://mcp.example.com/mcp/<key>`；OAuth 接入已在 M1 实测后放弃。安装器不直接改动已有 Caddy 站点。

## 文档

| 想了解什么 | 从这里开始 |
| --- | --- |
| 当前开发进度、验证结果、未完成事项 | [交接说明](docs/handoff.md) |
| M1 如何测试、何时可以继续开发 | [接入与验收](docs/acceptance.md) |
| Rust 模块、容器关系、M1–M5 范围 | [架构与实施顺序](docs/architecture.md) |
| 在线与离线安装、反代、升级、备份 | [部署与运维](docs/deployment.md) |
| 认证、网络和文件隔离能保护什么 | [安全边界](docs/security.md) |
| 正式版的 10 个工具、参数和任务行为 | [MCP 工具约定](docs/tools.md) |

本项目面向个人、单用户和单工作区。**能调用正式版 Shell 工具的人，能读取、修改、删除或上传整个工作区。** 不要把生产凭据或唯一一份项目数据放进沙箱。

许可证：[MIT](LICENSE)。
