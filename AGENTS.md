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
3. **脱敏日志存在盲区，引用前必须二次判断**
   - 现有脱敏器只替换白名单 `key=`（`file=`、`alist_path=` 等）的取值和 ≥6 个连续中文字符；`path=`、`delete- 标记跳过` / `原因:` 后的裸路径、≤5 字的中文目录名、英文/数字文件名都会漏出；
   - 看到可疑行不要复述原文，只描述技术结论（状态、错误码、时间线）。
4. **禁止把原始日志片段、文件名、路径贴进对话、commit、issue、PR**；仓库内只沉淀脱敏后的技术结论与排查方法。
5. 诊断结论可以引用日志行的**时间、状态、错误码、进度数值、任务 ID**，不得引用业务名称。

> 违反以上任一条，本次排查结果视为无效，需改用脱敏方式重做。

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
