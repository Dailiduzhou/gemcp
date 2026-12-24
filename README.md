# gemcp

让 Gemini 网页版通过远程 MCP 在自己的 Linux 服务器上读写项目、编译和测试。模型推理留在 Gemini Web，服务器只运行 Rust 网关和隔离的 Docker 开发沙箱，不需要另配模型 API Key。

网关通过 `tools/list` 公布 [11 个工具](docs/tools.md)。Gemini Web 通过 URL 路径中的静态密钥调用工具，项目已放弃 OAuth。

- 连通性检查用 `ping`，返回 `pong`。
- 浏览与修改工作区用 `workspace_snapshot`、`list_files`、`search_code`、`read_files`、`write_file` 和 `edit_file`。
- 执行命令和管理任务用 `exec_command`、`job_status` 和 `job_cancel`。抓取公网文本用 `web_fetch`。

`exec_command` 和 `web_fetch` 都标注为可访问外部网络。前者还标注为可能破坏数据，后者虽为只读，仍可通过 URL 外传数据。使用前请阅读[安全边界](docs/security.md)。

在 [Compose 部署](deploy/compose.yaml)中，网关通过 Unix 套接字 `/run/gemcp/worker.sock` 将调用转给 Worker。两个容器只共享 `data/run`。只有网关能访问 `data/auth`，只有 Worker 挂载工作区和缓存。

## 运行网关与沙箱

### 构建和传输镜像

在开发机的仓库根目录构建两个镜像，默认目标为网关。Dockerfile 仅支持 `linux/amd64`，Apple Silicon 上请保留下列交叉编译参数，原生 ARM 构建会失败。

```bash
docker buildx build --platform linux/amd64 -t gemcp-gateway:local --load .
docker buildx build --platform linux/amd64 --target sandbox -t gemcp-sandbox:local --load .
docker save -o gemcp-images.tar gemcp-gateway:local gemcp-sandbox:local
```

沙箱镜像自带 Bash、Git、rg、fd、curl、Python 3、Rust（含 clippy、rustfmt）、clang/LLVM/lld、libclang 和 uv；Rust 默认用 clang + lld 链接，cargo 与 uv 的缓存写入可重建的 `data/cache`。构建沙箱时可按需添加以下参数。

- `--build-arg GEMCP_FROM=gemcp-gateway:local` 复用构建器可见的同标签网关镜像中的二进制。
- `--build-arg 'CARGO_REGISTRY_MIRROR=sparse+https://<镜像源域名>/<索引路径>/'` 配置 Cargo 稀疏镜像源。首次启动时写入 `/cache/cargo/config.toml`，已有文件不会覆盖。
- `--build-arg 'DEBIAN_MIRROR=http://<镜像源域名>/debian'` 临时替换构建用的 Debian 源。

### 配置服务器

将镜像包传到服务器的仓库根目录。以下步骤适用于使用 iptables 后端的 Docker Engine 和已有的 Caddy 容器。首次部署时执行以下命令，升级时保留原有 `.env`。

```bash
docker load -i gemcp-images.tar
cd deploy && cp -n .env.example .env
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

**任一禁止目标能建立 TCP 连接时，Worker 会拒绝启动。** 运行期间默认每 30 秒复查一次，发现目标可达就进入隔离状态，取消运行中的任务并拒绝包括 `ping` 在内的请求。后续检查通过后自动恢复。重建沙箱网络后需重新应用并检查防火墙规则。

### 验证公网端点

将 [Caddy 示例](deploy/Caddyfile.example) 的域名改为实际域名，合并到现有配置，验证后重载。网关不发布宿主机端口。先用无效路径确认日志不会记录密钥，再在 `deploy/` 下用 `docker compose exec gateway gemcp key show` 查看端点。

在装有 curl 和 jq 的外部测试机上，从仓库根目录用 Bash 运行[六步冒烟脚本](scripts/mcp-smoke.sh)。脚本检查初始化、初始化通知、11 个工具名、`ping` 返回 `pong`、Worker 成功执行 `list_files`（`{"limit":1}`）和错误密钥返回 `401`。完整 URL 是凭据，避免把真实密钥写入命令历史。

```bash
read -rs -p 'MCP URL: ' endpoint
printf '\n'
scripts/mcp-smoke.sh "$endpoint"
unset endpoint
```

## 仅在本地测试网关

不设置 `GEMCP_WORKER_SOCKET` 时，网关仍列出 11 个工具，但只能直接响应 `ping`，其余调用返回 `sandbox unavailable`。在仓库根目录运行前两条命令，保持服务运行，在另一个终端执行最后一条查看端点。

```bash
cargo test --offline
GEMCP_DOMAIN=localhost cargo run --offline -- serve
cargo run --offline -- key show
```

## 使用 M5 安装器与发布包

在开发机仓库根目录运行 `scripts/package.sh`，脚本按 `Cargo.toml` 版本构建两个 `linux/amd64` 镜像并生成在线与离线发布包到 `dist/`。在线包按 `manifest.env` 中的 GHCR 引用拉取镜像；离线包附带 `images/gemcp-images.tar` 和 `SHA256SUMS`，安装时不访问镜像仓库。仅打包在线包用 `--no-build`，复用已有镜像 tar 用 `--image-tar FILE`。推送 `v*` tag 会触发 [发布工作流](.github/workflows/release.yml) 推送镜像并创建包含两个包的 GitHub Release。

将发布包传到目标 Linux 服务器并解压到部署目录（保留已有的 `.env`、`data/` 和 `backups/`），编辑 `.env` 后运行：

```bash
tar xzf gemcp-<版本>-linux-amd64-offline.tar.gz
cp -n .env.example .env
# 按上文配置 .env
sudo ./gemcpctl check
sudo ./gemcpctl install
sudo ./gemcpctl doctor
sudo ./gemcpctl info
```

`gemcpctl` 支持 `check`、`install`、`upgrade [--no-backup]`、`doctor`、`info`、`backup [DEST]`、`restore ARCHIVE` 和 `uninstall [--purge --yes]`。安装可重复执行，保留已有 `.env`、`manifest.env` 和 `data/auth` 密钥；升级默认先备份工作区；恢复前检查归档路径和文件类型并保留原工作区；默认卸载保留 `data/`、`.env` 和备份，只有同时给出 `--purge --yes` 才删除 `data/`。认证沿用 URL 路径中的静态密钥，Gemini 端点为 `https://<公网域名>/mcp/<key>`；项目已放弃 OAuth。安装器不直接改动已有 Caddy 站点，需按 [`Caddyfile.example`](deploy/Caddyfile.example) 手动合并配置。

## 持续集成

[CI 工作流](.github/workflows/ci.yml) 在 push 和 pull request 上运行 `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings`、`cargo test --locked`、脚本语法与 `bash tests/scripts/ctl_test.sh`，并构建网关镜像校验二进制。[发布工作流](.github/workflows/release.yml) 在 `v*` tag 上重新验证后推送两个镜像到 GHCR 并发布在线、离线包。本地可运行 `bash tests/scripts/ctl_test.sh` 复现安装器与打包测试。CI 与 M5 代码使用 GPT-6.3-Astra 开发。

## 文档

| 想了解什么 | 从这里开始 |
| --- | --- |
| 当前开发进度、验证结果、未完成事项 | [交接说明](docs/handoff.md) |
| 各阶段验收结果与待测项 | [接入与验收](docs/acceptance.md) |
| Rust 模块、容器关系、M1–M5 范围与 CI | [架构与实施顺序](docs/architecture.md) |
| Compose 部署、六步冒烟、升级与备份 | [部署与运维](docs/deployment.md) |
| 认证、网络和文件隔离能保护什么 | [安全边界](docs/security.md) |
| 11 个工具的参数、输出上限和任务续读 | [MCP 工具约定](docs/tools.md) |

本项目面向个人、单用户和单工作区。**能调用 Shell 工具的人，能读取、修改、删除或上传整个工作区。** 不要把生产凭据或唯一一份项目数据放进沙箱。

许可证：[MIT](LICENSE)。
