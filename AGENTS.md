# AGENTS.md

## 排查红线（隐私 / 脱敏，最高优先级，所有 Agent 必须遵守）

本工具处理用户私人文件，文件名、目录名、路径可能包含敏感内容。原始名称一旦进入大模型上下文，会导致会话被风控中断、Agent 无法工作。排查本机任何问题（日志分析、队列/历史状态核对、故障定位）都必须遵守：

1. **禁止读取、打印、引用原始文件名 / 目录名 / 路径**
   - 禁止直接读取或展示 `queue.json`、`history.json`、`config.json`、`blocked_files.json`、`cleanup.json` 中的 `file`、`alist_path`、`last_alist_path`、`target_path` 等字段；
   - 禁止对原始日志、用户目录做会暴露名称的 `cat` / `grep` / `ls`；
   - 需要核对队列/历史状态时，只允许程序化读取并输出 `status`、`progress`、`retry_count`、时间戳、字节数等非名称字段，名称字段一律打码或只给长度。
2. **只看脱敏日志**
   - 优先读官方脱敏副本：`%TEMP%\openlist-uploader-redacted-logs\alist-YYYY-MM-DD.log`（日志同步生成），或远程日志服务 `-redacted` 目录；
   - 脱敏副本有延迟时，在本地按 `src-tauri/src/services/log_redact.rs` 同算法重新生成脱敏文件后再查看；脱敏产物只写临时目录，严禁把原文打印到终端或对话。
3. **脱敏规则与已知盲区，引用前必须二次判断**
   - 现有脱敏器（`src-tauri/src/services/log_redact.rs`）覆盖：① 敏感 `key=` 取值（`file=`、`file_path=`、`path=`、`alist_path=`、`dir_path=`、`relative_path=`、`target=`/`target_*=`、`folder_*=`、`file_name=`、`task_name=`、`out_dir=`、`src=`、`rar=`/`rar_path=`、`last_alist_path=`、`alist_last_target=`、`exe=`/`exe_path=`、`reg=`、`working_dir=`、`new_path=`、`original=`、`renamed=`，引号包裹时只替换引号内部）；② 诊断转储 `raw=`/`body=`/`data=`/`parts=` 从 key 后整段替换到行尾；③ 没有 key 的裸路径（盘符路径 `C:\...`、UNC `\\...`、POSIX 绝对路径 `/...`，含错误信息里 `[path]` 形式）；④ 不在固定文案白名单里的 ≥2 个连续中文字符段。
   - 仍可能漏出的情况：单字中文名称；名称恰好等于源码固定文案（白名单里的 2 字词如"上传"、"文件"等）且以裸值出现；没有前导 `/` 的相对路径；`message=`/`error=` 等自由文本里的英文/数字文件名（路径形式会被裸路径规则兜住）；URL 的 host/接口段（`http://...` 不视为路径）。
   - 固定文案白名单由 `scripts/gen_redact_whitelist.py` 从源码字符串生成，写入 `src-tauri/src/services/redact_whitelist.txt`；新增日志文案后重新运行脚本即可（不更新只会让新文案显示为占位符，不影响安全性）。
   - 看到可疑行不要复述原文，只描述技术结论（状态、错误码、时间线）。
4. **禁止把原始日志片段、文件名、路径贴进对话、commit、issue、PR**；仓库内只沉淀脱敏后的技术结论与排查方法。
5. 诊断结论可以引用日志行的**时间、状态、错误码、进度数值、任务 ID**，不得引用业务名称。

> 违反以上任一条，本次排查结果视为无效，需改用脱敏方式重做。

## 开发约定（自旧 Agent 记忆迁移）

- **配置向后兼容**：Rust 配置/任务结构体新增字段必须加 `#[serde(default)]` 或 `#[serde(default = "fn_name")]`，否则旧用户配置反序列化失败会回退 `DEFAULT_APP_CONFIG`，导致账号凭据丢失；前端 `types.ts` 的 `normalizeAppConfig` 同步补默认值。
- **上传协议**：默认 Stream（`PUT /api/fs/put`，流式 body），可选 Form（`PUT /api/fs/form`，multipart field `file`）；`As-Task`、`File-Path` 必须作为 HTTP 请求头传递，不能放 query 参数；大文件用 `ReaderStream` / `Part::stream_with_length` 避免内存暴涨。
- **Tauri v2**：文件拖拽用 `getCurrentWebview().onDragDropEvent()`（不能用 v1 的 `tauri://file-drop`）；新增命令须在 `src-tauri/src/lib.rs` 的 `invoke_handler` 注册；状态经 `Builder::manage` 注入。
- **构建**：前端 `npm run build`（`tsc && vite build`）；完整打包 `npm run tauri build`（Windows 仅 NSIS EXE）；CI 见 `.github/workflows/build-windows.yml`。
- **日志**：关键流程、外部请求/响应、错误上下文必须记录日志；新增或修改日志文案后运行 `python scripts/gen_redact_whitelist.py` 刷新脱敏白名单。详细开发手册见 `docs/开发指南.md`。

## CI/CD 规约

### GitHub Actions 构建监听

每次 `git push` 后，必须检查 GitHub Actions 构建结果：

1. **获取构建状态**：通过 GitHub API 查看 `https://api.github.com/repos/tomcat927/openlist-uploader/actions/runs?per_page=1`
2. **等待构建完成**：构建约 8-10 分钟，轮询直到 `status` 变为 `completed`
3. **检查构建结果**：
   - 如果 `conclusion` 为 `success`：构建成功，任务完成
   - 如果 `conclusion` 为 `failure`：获取构建日志，分析错误，修复代码，push，重复直到构建成功
4. **获取日志**：通过 API 获取失败的 job 日志：
   - `GET /repos/{owner}/{repo}/actions/runs/{run_id}/jobs` 获取 job_id
   - `GET /repos/{owner}/{repo}/actions/jobs/{job_id}/logs` 获取日志内容
   - 过滤 `error`、`Error`、`fail` 关键字定位错误
5. **常见错误处理**：
   - Rust 编译错误（`error[E0xxx]`）：检查类型不匹配、所有权问题、await 位置等
   - 前端编译错误（`TSxxxx`）：检查 TypeScript 类型
   - 构建步骤失败：检查依赖版本、路径问题

### 认证

GitHub API 需要 token 认证，使用 `Authorization: Bearer <token>` header。token 从环境或用户提供，不在代码中硬编码。

### 仓库信息

- 仓库：`tomcat927/openlist-uploader`
- 默认分支：`master`
- 构建 workflow：`.github/workflows/build-windows.yml`
- 构建触发：push 到 master 或手动 workflow_dispatch
- 并发策略：`cancel-in-progress: true`，新 push 取消旧构建
