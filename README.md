# gemcp

让 Gemini 网页版通过远程 MCP 在自己的 Linux 服务器上读写项目、编译和测试。模型推理留在 Gemini Web，服务器只运行 Rust 网关和隔离的 Docker 开发沙箱，不需要另配模型 API Key。

**当前状态：设计已确认，尚未实现。** 仓库目前只有设计与验收文档，没有可执行程序、镜像或安装包。下文的命令和配置是交付目标，不是当前可运行的安装步骤。

## 第一个可验证版本

M1 只做一件事：在 Gemini Developer Mode 中添加一个公网 HTTPS 端点，发现 `ping` 工具并收到 `pong`。原型使用独立测试密钥，没有文件访问、命令执行、Worker 或 Docker 管理权限。若 Gemini 不接受带密钥的 URL，就停止这条路线，先验证 OAuth，不开放匿名入口。

具体操作和通过条件见 [M1 接入验收](docs/acceptance.md)。通过本地协议测试不等于通过 Gemini 实测。

## 正式版的部署目标

准备一台 Linux 服务器、Docker Engine 和 Compose v2，将已有备案域名的独立子域名指向服务器，复用 Caddy 提供 HTTPS。解压发布包后：

```bash
cp .env.example .env
# 设置 GEMCP_DOMAIN=mcp.example.com
sudo ./gemcpctl check
sudo ./gemcpctl install
```

检查并应用生成的 Caddy 配置，再运行 `sudo ./gemcpctl doctor` 和 `sudo ./gemcpctl info`。默认使用 OAuth，Gemini 端点为 `https://mcp.example.com/mcp`。安装器不直接改动已有 Caddy 站点。

## 文档

| 想了解什么 | 从这里开始 |
| --- | --- |
| M1 如何测试、何时可以继续开发 | [接入与验收](docs/acceptance.md) |
| Rust 模块、容器关系、M1–M5 范围 | [架构与实施顺序](docs/architecture.md) |
| 在线与离线安装、反代、升级、备份 | [部署与运维](docs/deployment.md) |
| 认证、网络和文件隔离能保护什么 | [安全边界](docs/security.md) |
| 正式版的 10 个工具、参数和任务行为 | [MCP 工具约定](docs/tools.md) |

本项目面向个人、单用户和单工作区。**能调用正式版 Shell 工具的人，能读取、修改、删除或上传整个工作区。** 不要把生产凭据或唯一一份项目数据放进沙箱。

许可证：[MIT](LICENSE)。
