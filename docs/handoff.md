# 交接说明：开发与验证状态

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [工具](tools.md) · [验收](acceptance.md)

本文记录当前代码状态、自动化验证范围、已知限制和后续工作，不记录具体部署环境、时间点或个人运维记录。

## 当前状态一览

| 项目 | 状态 |
| --- | --- |
| M1 接入（Key 认证、`ping`） | 已实现，协议、认证与密钥管理由自动测试覆盖 |
| M2 OAuth 授权服务器 | **已放弃**，静态路径密钥是唯一正式认证方式 |
| M3 沙箱（双容器、Unix Socket、出站隔离、非 root、资源限制） | 已实现；网络、权限、运行期隔离与重启类验收项需在目标 Docker 主机按[验收清单](acceptance.md)验证 |
| M4 工具 | 已实现，`tools/list` 返回 `ping` 和 10 个工具；文件、命令、任务与网页抓取由自动测试覆盖 |
| M5 发布与 CI | 已实现 `gemcpctl`、在线/离线发布包与 GitHub Actions CI；安装、升级、备份恢复、卸载与打包由离线脚本测试覆盖 |

## 代码审查与修复

针对工作区文件操作、任务生命周期与隔离状态、网页抓取与协议边界的高、中、低优先级问题已分三次修复：

- 隔离失败时取消运行中的任务并阻止创建新任务，恢复后重新接收任务；Worker 关闭时清理进程组；任务 ID 加入实例随机前缀，日志按任务预留容量并报告写入失败；前台等待受网关超时预算限制。
- 用 `openat2` 限制路径，原子替换前复核临时文件 inode；限制文件大小、遍历、diff 和阻塞操作并发；隔离快照的 Git 配置；修正长行截断后的续读位置。
- 流式限制网页响应头和正文，忽略重定向正文，收紧 IPv6 检查；内部协议每帧上限降为 4 MiB，网关校验结构化结果的类型和大小。

[剩余风险](security.md#工作区与命令)包括非 Linux 或旧内核回退时祖先目录可能被移出工作区、同一 UID 的进程在检查后并发改写文件，以及脱离任务进程组的子进程逃过清理。Compose 禁用沙箱 IPv6，地址校验测试不代表已验证 IPv6 公网连通性。

## 自动化验证

- `cargo fmt --check`、`cargo clippy --offline --all-targets -- -D warnings`、`cargo test --offline` 覆盖 MCP 协议、输出预算与 UTF-8 截断、文件工具路径/编辑/截断、任务生命周期/进程组清理/日志与淘汰、网页抓取地址校验与内容提取。
- `bash tests/scripts/ctl_test.sh` 使用命令桩离线验证 `gemcpctl` 与 `scripts/package.sh`：预检、离线/在线安装、重复安装、升级备份、`doctor`/`info`、备份恢复与失败回滚、拒绝路径穿越/绝对路径/符号链接/硬链接/空归档、保留数据卸载，以及在线/离线包布局与校验文件。
- GitHub Actions 的 CI 工作流包含 `test`、`scripts`、`gateway-image` 三个 job；发布工作流在 `v*` tag 上重新验证、推送两个镜像到 GHCR，并创建附带在线/离线包的 GitHub Release。

## M5 发布与 CI

- `gemcpctl` 支持 `check`、`install`、`upgrade [--no-backup]`、`doctor`、`info`、`backup [DEST]`、`restore ARCHIVE` 和 `uninstall [--purge --yes]`。安装幂等，保留已有 `.env`、`manifest.env` 和 `data/auth` 密钥；离线安装先校验 `SHA256SUMS` 中的镜像 tar 条目再 `docker load`；升级默认先暂停 Worker 备份工作区；恢复只接受 `workspace/` 下的目录和常规文件，失败时回滚；默认卸载保留 `data/`。
- `scripts/package.sh` 按 `Cargo.toml` 版本生成 `linux/amd64` 在线与离线发布包及 `.sha256`，支持 `--no-build`、`--image-tar`、`--push` 和 `--registry`；打包时更新包内 `.env.example` 的镜像标签，并将 registry 前缀规范为小写。
- `.github/workflows/ci.yml` 在 push/PR 上运行格式、Clippy、Rust 测试、脚本语法与 `ctl_test.sh`、网关镜像构建；`.github/workflows/release.yml` 在 `v*` tag 上发布镜像和发布包。
- M5 与 CI 代码使用 GPT-6.3-Astra 通过 `codex exec` 开发，本地复核完成。

## 本地验证命令

```bash
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
cargo test --offline
bash tests/scripts/ctl_test.sh
```

## 后续工作

1. 在目标部署环境按[接入与验收](acceptance.md)完成手动验收项，尤其是备份恢复、保留数据卸载、容器/守护进程/整机重启和公网冒烟。
2. 按需打 `v*` tag 触发发布工作流，确认 GHCR 推送和在线/离线包资产。
3. 接口、限额或安全边界变化时同步更新 `docs/tools.md`、`docs/security.md`、`docs/deployment.md` 和 `docs/acceptance.md`。
