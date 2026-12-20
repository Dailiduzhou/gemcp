# MCP 工具约定

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [验收](acceptance.md)

**自 0.2.0 起，网关和 Worker 已支持 `ping` 和下表的 10 个 M4 工具。** `tools/list` 返回 11 项。通过 `tools/call` 调用 `ping` 无需参数，文本结果为 `pong`，与 JSON-RPC 协议层的 `ping` 不同。

## 正式工具清单

所有文件路径使用相对 `/workspace` 的路径。下表 `?` 表示可选参数。只读、破坏性和外部访问分别对应 `readOnlyHint`、`destructiveHint` 和 `openWorldHint`，不是权限控制。工具清单在同一发布版本内保持稳定。

| 工具 | 参数与用途 | 只读 | 可能破坏 | 外部访问 |
| --- | --- | :---: | :---: | :---: |
| `workspace_snapshot` | `path?`：项目结构、关键文件、Git 状态和开发工具版本 | 是 | 否 | 否 |
| `list_files` | `path?`, `glob?`, `limit?`：按目录与模式找文件 | 是 | 否 | 否 |
| `search_code` | `query`, `path?`, `regex?`, `context_lines?`：文本或正则搜索 | 是 | 否 | 否 |
| `read_files` | `files`：一次读 1–10 个文件或行区间 | 是 | 否 | 否 |
| `write_file` | `path`, `content`, `mode`：`create`、`overwrite` 或 `append` | 否 | 是 | 否 |
| `edit_file` | `path`, `edits`, `expected_hash?`：同一文件内批量精确替换，返回 diff | 否 | 是 | 否 |
| `exec_command` | `command`, `cwd?`, `background?`, `timeout_secs?`：容器内 Bash | 否 | 是 | 是 |
| `job_status` | `job_id`, `cursor?`：读取状态、增量日志与退出码 | 是 | 否 | 否 |
| `job_cancel` | `job_id`：停止任务进程组 | 否 | 是 | 否 |
| `web_fetch` | `url`：抓取公网 HTTP(S) 页面并提取正文 | 是 | 否 | 是 |

## 实现约定

- 每次调用的工具文本默认最多 32 KiB（`GEMCP_MAX_OUTPUT_BYTES`，范围 `1024..=1048576` 字节）。截断时保持 UTF-8 有效，能续读时给出行号或游标。网关返回前再次检查文本长度。
- 内部协议每帧最多 4 MiB。除 `ping` 外，Worker 返回的 `structured` 如存在，必须是 JSON 对象，序列化后不超过 `max(2 × max_output_bytes, 16 KiB)`，否则网关返回协议类工具错误。
- `workspace_snapshot` 报告项目结构、关键文件大小、可安全获取的 Git 状态和工具版本，通过目录描述符固定工作目录，在清理过的环境中用私有 Git 元数据查询，不加载仓库配置或执行钩子、过滤器。仓库布局不支持或元数据过大时可能省略 Git 状态。
- 快照、列表和搜索默认排除 `.git`、`node_modules`、`target`、`.venv`、`__pycache__`、`dist`、`build`。
- 单目录最多检查 10,000 项，一次遍历最多 50,000 项。`search_code` 最多检查 5,000 个候选文件，跳过的二进制文件和大于 2 MiB 的文件也计入上限。Worker 最多并发执行 4 个阻塞文件操作。路径、链接与特殊文件检查见[安全边界](security.md)。

### 文件读写

Linux 上进入子目录和打开目标时用 `openat2` 限制路径，原子替换前复核临时文件的 inode。回退机制和并发风险见[工作区与命令](security.md#工作区与命令)。

`read_files` 以 1 为起始行号，起止行都包含在内。省略行号表示从头读取至内容结束或预算用尽。成功时按文件返回实际范围、内容和完整文件的 SHA-256 摘要（`hash` 格式为 `sha256:<十六进制摘要>`），跳过二进制内容；个别失败不丢弃其他文件的成功结果。

读取和编辑的单文件上限为 32 MiB（包括编辑后的内容），超限报 `too_large`。续读时把 `next_line` 传给 `start_line`。若单行被截短，`line_truncated: true` 表示该行余下内容已省略，`next_line` 会跳到下一行。

```json
{
  "files": [
    {"path": "Cargo.toml"},
    {"path": "src/main.rs", "start_line": 20, "end_line": 65}
  ]
}
```

`write_file` 必须显式选择模式，`create` 排他创建，`overwrite` 通过同目录临时文件原子替换，`append` 直接追加，文件不存在时创建。

`edit_file` 每次提交 1–50 处替换。示例如下。

```json
{
  "path": "src/main.rs",
  "edits": [
    {"old_text": "let port = 8080;", "new_text": "let port = 8765;"}
  ]
}
```

所有替换在同一原始版本上校验。拒绝空匹配、零匹配、多处匹配和相互重叠的编辑。提供 `expected_hash` 时必须与读取版本一致。先验证整批修改，再以同目录临时文件和原子替换尽量减少部分写入；检测到并发冲突时返回错误，不自动重试或覆写。生成 unified diff 时按输出预算截断并标明省略。外部 Shell 不遵守文件工具的锁，不承诺跨进程事务。

### 命令与任务

```json
{"command":"cargo test","cwd":".","timeout_secs":900}
```

短命令直接返回结果。前台等待上限取三者中的最小值：`GEMCP_COMMAND_WAIT_SECS`（默认 5 秒，可设 1–60 秒）、网关注入的等待预算（Worker 调用超时减 2 秒，最低为 0）和 20 秒。等待结束时命令仍在运行，或指定 `background: true` 时，返回任务 ID，原命令继续执行。

```json
{"status":"running","job_id":"job_<prefix>_01","elapsed_ms":5000,"output":"Compiling …","next_cursor":"13","dropped_bytes":0}
```

`job_id` 包含每个 Worker 实例随机生成的 16 位十六进制前缀和递增序号。请原样保存并传回，Worker 重启后旧 ID 返回 `unknown_job`。

继续调用 `job_status`，传入 `job_id` 和上次的 `next_cursor`；正常退出时返回退出码，因信号终止时 `exit_code` 为 `null`，另给出 `signal`。`job_status` 不取消任务，取消必须单独调用 `job_cancel`。

| 规则 | 默认行为 |
| --- | --- |
| 任务状态 | `running`、`completed`、`failed`、`cancelled`、`timed_out`；已失效的 ID 返回明确错误 |
| 执行期限 | `GEMCP_COMMAND_TIMEOUT_SECS` 默认 600 秒，上限 1800 秒，从进程启动算起 |
| 并发 | `GEMCP_MAX_JOBS=2`，同时最多 2 个命令，超限返回忙，不无限排队 |
| 取消与超时 | 向进程组发送 `SIGTERM`，等待 0.5 秒后发送 `SIGKILL` 清理剩余进程 |
| 日志 | 合并标准输出和标准错误，仅保留最后 8 MiB。游标是从日志开头算起的绝对字节偏移，`dropped_bytes` 表示已丢弃字节数，游标落后时返回 `gap=true` |
| 淘汰 | 创建任务前从 64 MiB 总预算中预留 8 MiB，空间不足时先淘汰最早结束的任务。已结束任务最多保留 30 分钟、至多 32 个 |
| 生命周期 | 状态在 Worker 内存，日志为临时文件。Gateway 重启不取消任务，Worker 关闭时取消全部任务并清理进程组 |

日志写入失败时仍继续读取输出管道，结果包含 `log_error: true` 和 `[log capture failed: some output was not retained]`。

隔离复查失败时，Worker 取消运行中的任务、终止进程组并停止接收新任务。隔离期间所有请求（含 `job_status` 和 `job_cancel`）均被拒绝。若创建任务时恰逢进入隔离，可能返回 `quarantined`。复查通过后重新接受任务。

### 网页抓取

`web_fetch` 仅接受无凭据的 HTTP(S) URL，端口限 80、443。DNS 结果只要有一个非公网地址就拒绝请求。Worker 禁用 curl 配置、代理和 URL 通配展开，将域名固定到已验证的 IP。最多跟随 5 次重定向，逐跳重新校验。

IPv4 映射地址按 IPv4 校验，IPv6 只允许 `2000::/3` 中通过[特殊网段检查](security.md#网页抓取与-ssrf-防护)的地址。

全程限时 15 秒。Worker 从 curl 标准输出（`-D -`）流式读取响应头和正文，分别限制为 128 KiB 和 2 MiB，不使用 `--max-filesize`。重定向按状态码和 `Location` 处理，忽略正文及其声明长度。支持的 2xx 正文超限时，无论是否提供 `Content-Length`，均返回 `truncated: true`。

仅接受未压缩内容（`identity`）。支持 `text/*`（含 HTML、纯文本和 Markdown）、`application/xhtml+xml` 和 `application/json`。按字符集解码，从 HTML 和 XHTML 提取正文，不运行脚本。结果包含来源、状态码、截断信息和 `[untrusted web content]` 标记。
