# MCP 工具约定

[首页](../README.md) · [架构](architecture.md) · [部署](deployment.md) · [安全](security.md) · [验收](acceptance.md)

**M1 只提供 `ping`，无参数，文本结果为 `pong`。** 它是 MCP `tools/call` 可调用的工具，不是 JSON-RPC 协议层的 `ping`。本页其余内容是 M4 的设计，参数名供实现和测试对照，尚未发布。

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

`workspace_snapshot` 只读取项目元数据，不执行仓库内脚本或项目提供的工具。列表和搜索默认排除 `.git`、`node_modules`、`target` 等目录。路径、链接与特殊文件检查见 [安全边界](security.md)。

## 文件读写

`read_files` 以 1 为起始行号，起止行都包含在内。省略行号表示从头读取至内容结束或预算用尽。按文件返回实际范围、内容或错误，跳过二进制内容；个别失败不丢弃其他文件的成功结果。

```json
{
  "files": [
    {"path": "Cargo.toml"},
    {"path": "src/main.rs", "start_line": 20, "end_line": 65}
  ]
}
```

`write_file` 必须显式选择模式，`create` 不覆盖已存在文件。`edit_file` 示例：

```json
{
  "path": "src/main.rs",
  "edits": [
    {"old_text": "let port = 8080;", "new_text": "let port = 8765;"}
  ]
}
```

所有替换在同一原始版本上校验。拒绝空匹配、零匹配、多处匹配和相互重叠的编辑。提供 `expected_hash` 时必须与读取版本一致。先验证整批修改，再以同目录临时文件和原子替换尽量减少部分写入；检测到并发冲突时返回错误，不自动重试或覆写。成功返回 unified diff，超出预算时明确截断。外部 Shell 不遵守文件工具的锁，不承诺跨进程事务。

## 命令与任务

```json
{"command":"cargo test","cwd":".","timeout_secs":900}
```

短命令直接返回结果。超过 5 秒尚未结束，或调用时指定 `background: true`，返回任务 ID。等待阈值不是终止期限，不重新启动命令。

```json
{"status":"running","job_id":"job_01","elapsed_ms":5000,"output":"Compiling …","next_cursor":"12"}
```

继续调用 `job_status`，传入 `job_id` 和上次的 `next_cursor`；最终结果包含实际退出码。`job_status` 不取消任务，取消必须单独调用 `job_cancel`。

| 规则 | 默认行为 |
| --- | --- |
| 任务状态 | `running`、`completed`、`failed`、`cancelled`、`timed_out`；已失效的 ID 返回明确错误 |
| 执行期限 | 默认 600 秒，上限 1800 秒，从进程启动算起 |
| 并发 | 同时最多 2 个命令，超限返回忙，不无限排队 |
| 取消与超时 | 先请求终止进程组，宽限期后强制停止并回收；不将单个子进程退出当作全组清理完成 |
| 日志 | 单任务最多 8 MiB，超限保留尾部并报告丢失区间；结束后保留 30 分钟，并限制总存储 |
| 生命周期 | 状态在 Worker 内存，日志为临时文件。Gateway 重启不取消任务，Worker 重启后旧任务失效 |

## 网页和输出

`web_fetch` 只做轻量 HTTP(S) 获取，不运行浏览器脚本，不携带网关凭据，不直接保存文件。校验解析后的连接目标和每一跳重定向，限制协议、跳数、连接及读取时间、解压后的正文大小。不得因 DNS 再解析访问未验证地址。返回来源、正文和截断标记，显式注明内容来自不可信网页。

每次调用默认最多返回 32 KiB 工具内容，保持 UTF-8 有效并预留截断信息。提供文本结果，结构化字段作为补充。能继续读取时给出行号或游标。参数或协议错误与工具执行失败分开表达；命令退出非零、编辑冲突、沙箱不可用均不能伪装成成功。不要将内部堆栈、凭据或宿主机路径返回模型。
