# 部署与运维

[首页](../README.md) · [架构](architecture.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

当前既可使用 [Compose](../deploy/compose.yaml) 手动部署，也可使用 M5 发布包和 `gemcpctl` 安装，两者复用同一套部署文件与已有的 Caddy 容器。安装器和发布包见[第 6 节](#6-m5-安装器与发布包)。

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
docker buildx build --platform linux/amd64 --target gateway -t gemcp-gateway:local --load .
docker buildx build --platform linux/amd64 --target sandbox -t gemcp-sandbox:local --load .
docker save -o gemcp-images.tar gemcp-gateway:local gemcp-sandbox:local
```

沙箱构建可用 `GEMCP_FROM` 复用同版本网关二进制，用 `CARGO_REGISTRY_MIRROR` 指定稀疏索引。参数示例见[镜像构建说明](../README.md#构建和传输镜像)。也可在仓库根目录运行 `scripts/package.sh` 一次生成在线与离线发布包，见[第 6 节](#6-m5-安装器与发布包)。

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

[防火墙脚本](../deploy/firewall.sh) 的 `check` 核对规则并在 Worker 内执行 `gemcp probe-isolation`。检查失败时先排查规则和探测目标，重建网络后重新应用并检查规则。`install-unit` 启用 `gemcp-firewall.service`，用于开机时在 Docker 启动后重建规则；规则未就绪时 Worker 自检失败并拒绝启动，规则恢复后自动恢复。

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
- 升级前备份 `data/workspace`，单独保护 `data/auth`。同时更新两项镜像标签，执行 `docker compose up -d` 后复查隔离和公网端点。`data/cache` 可重建，`data/run` 只用于共享套接字。使用发布包时改用 `sudo ./gemcpctl upgrade`，它会先备份工作区、按 `manifest.env` 使用新镜像并复查隔离。

| 项目 | Gateway | Sandbox |
| --- | ---: | ---: |
| CPU | 0.5 核 | 1.5 核 |
| 内存上限 | 128 MiB | 384 MiB |
| 内存与 Swap 合计上限 | 128 MiB | 1280 MiB |
| PID 上限 | 64 | 256 |
| `/tmp` tmpfs | — | `192m` |

以上为 Compose 默认上限。实际可用 Swap 取决于宿主机。

**Cargo 依赖拉取超时可通过镜像源解决。** 构建参数 `CARGO_REGISTRY_MIRROR` 写入镜像环境变量 `GEMCP_CARGO_MIRROR`。[入口脚本](../docker/sandbox-entrypoint.sh) 在配置缺失时生成 `/cache/cargo/config.toml`，不会覆盖缓存中已有的配置；需要时也可通过构建参数 `PIP_INDEX_URL` 指定 PyPI 镜像。

## 6. M5 安装器与发布包

### 构建发布包

在仓库根目录执行 `scripts/package.sh`。脚本按 `Cargo.toml` 版本构建两个 `linux/amd64` 镜像并输出到 `dist/`：

```bash
scripts/package.sh --registry ghcr.io/<小写用户或组织>
```

可用参数：`--version V` 覆盖版本（必须与 `Cargo.toml` 一致）；`--no-build` 只生成在线包；`--image-tar FILE` 复用已有镜像 tar 并生成在线、离线两个包；`--push` 在打包后把两个镜像推送到 `--registry` 指定的仓库（需先 `docker login`）；`--out DIR` 修改输出目录。

生成的文件：

- `dist/gemcp-<版本>-linux-amd64-online.tar.gz`：含 `gemcpctl`、`.env.example`、`compose.yaml`、`firewall.sh`、`Caddyfile.example`、`manifest.env` 和 `SHA256SUMS`。安装时按 `manifest.env` 中的 `GEMCP_GATEWAY_REF`、`GEMCP_SANDBOX_REF` 拉取镜像并打标签。
- `dist/gemcp-<版本>-linux-amd64-offline.tar.gz`：额外包含 `images/gemcp-images.tar`，安装时先按 `SHA256SUMS` 校验镜像归档再 `docker load`，不访问镜像仓库。
- 每个 tar 包旁的 `.sha256` 校验文件。

发布包内 `manifest.env` 记录版本、本地镜像标签、GHCR 引用、镜像 tar 路径和 `linux/amd64` 平台。包内文件可直接用 `sha256sum -c SHA256SUMS` 校验；`gemcpctl` 加载离线镜像前还会确认 `SHA256SUMS` 明确包含镜像 tar 条目。

### 在目标服务器安装

将发布包传到服务器并解压到部署目录（解压出的文件位于当前目录；保留已有的 `.env`、`data/` 与 `backups/`），然后编辑 `.env`：

```bash
tar xzf gemcp-<版本>-linux-amd64-offline.tar.gz
cp -n .env.example .env
# 按第 3 节编辑 .env
sudo ./gemcpctl check
sudo ./gemcpctl install
```

`check` 只读检查 root、Linux x86_64、Docker/Compose、`DOCKER-USER` 链、`.env` 与 `manifest.env` 字段、镜像来源（离线校验 `SHA256SUMS`，在线检查引用）、Caddy 所在边缘网络和必需工具；存在失败时逐项输出 `FAIL:` 并以非零退出。

`install` 先运行 `check`，然后创建 UID 10001 拥有的 `data/auth`、`data/run`（`0700`）和 `data/workspace`、`data/cache`（`0755`），按离线或在线方式取得镜像，依次执行 `docker compose create`、`firewall.sh apply`、`docker compose up -d`、`firewall.sh check` 和 `firewall.sh install-unit`。重复执行安装是幂等的，不覆盖已有 `.env`、`manifest.env` 和 `data/auth` 中的密钥。

安装后按第 4 节手动合并 [Caddy 配置](../deploy/Caddyfile.example) 并重载，再运行：

```bash
sudo ./gemcpctl doctor
sudo ./gemcpctl info
```

`doctor` 检查配置、两个容器是否运行、网关 `healthcheck`、Worker 隔离探测、防火墙规则和 `data/auth/test-key` 权限；`info` 打印版本、镜像、目录状态和端点 URL，并提示完整 URL 是凭据。

### 升级、备份、恢复与卸载

| 命令 | 行为 |
| --- | --- |
| `sudo ./gemcpctl upgrade [--no-backup]` | 默认先停止 Worker 备份 `data/workspace`，再按新 `manifest.env` 加载/拉取镜像、`docker compose up -d` 并复查隔离。保留 `.env`、`data/auth` 密钥和数据；若 `.env` 中镜像标签与 manifest 不同会提示，`gemcpctl` 始终使用 manifest 标签。 |
| `sudo ./gemcpctl backup [DEST]` | 默认写出 `backups/workspace-<UTC>.tar.gz` 及 `.sha256`。只归档 `data/workspace`，不包含 `data/auth`、`data/cache` 或 `data/run`；归档前后自动暂停和恢复 Worker。归档含链接或特殊文件时会提示，该归档不能直接用 `restore` 恢复。 |
| `sudo ./gemcpctl restore ARCHIVE` | 先校验可选 `.sha256` 和归档条目：必须是 `workspace/` 下的相对路径，只允许目录和常规文件，拒绝 `..`、绝对路径、符号链接、硬链接和设备。检查通过后停止 Worker、解包到临时目录、把旧目录改名为 `data/workspace.prev-<UTC>` 再替换并 `chown -R 10001:10001`；失败时回滚并恢复 Worker。 |
| `sudo ./gemcpctl uninstall` | 移除防火墙规则与 systemd 单元并执行 `docker compose down`；默认保留 `data/`、`.env`、`manifest.env` 与 `backups/`。 |
| `sudo ./gemcpctl uninstall --purge --yes` | 在上一项基础上删除 `data/`；缺少 `--yes` 时拒绝执行且不删除任何数据。 |

升级时把新发布包解压到原部署目录即可覆盖 `gemcpctl`、部署文件、`manifest.env`、`SHA256SUMS` 和 `images/`，不会删除 `.env`、`data/` 或 `backups/`；随后运行 `sudo ./gemcpctl upgrade`。从离线包切换到在线包时，先删除旧的 `images/gemcp-images.tar`，否则残留的离线镜像会因不在新 `SHA256SUMS` 中而校验失败（`check` 会提示移除该文件）。`data/cache` 可重建，`data/auth` 应单独保护并随发布备份。管理员仍负责 Caddy 站点合并与重载。

### CI 与本地复现

[CI 工作流](../.github/workflows/ci.yml) 在 push 和 pull request 上运行 `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings`、`cargo test --locked`、脚本语法检查、`bash tests/scripts/ctl_test.sh` 及网关镜像构建。[发布工作流](../.github/workflows/release.yml) 在 `v*` tag 上重新执行格式、Clippy 和测试，通过后构建并推送两个镜像到 GHCR，生成并校验在线/离线包，再创建 GitHub Release。

本地可用 `bash tests/scripts/ctl_test.sh` 离线验证 `gemcpctl` 和 `scripts/package.sh`（使用命令桩，不调用真实 Docker）。M5 与 CI 代码使用 GPT-6.3-Astra 开发。
