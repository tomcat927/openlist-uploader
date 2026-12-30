use tauri::{State, Emitter};
use crate::models::*;
use crate::services::queue_manager::{revalidate_blocked_record, QueueManager};
use crate::services::alist_client::AlistClient;
use crate::utils::storage::Storage;
use crate::utils::log::log;
use std::sync::Arc;
use tokio::sync::Mutex;

/// 分卷压缩串行队列：同一时间只允许一个 rar.exe 进程（CPU/IO 密集，并发反而更慢）
static SPLIT_COMPRESS_MUTEX: std::sync::OnceLock<Arc<Mutex<()>>> = std::sync::OnceLock::new();

/// 压缩事件载荷：带文件路径标识，前端按记录分别显示进度
#[derive(Clone, serde::Serialize)]
struct CompressEvent {
    file_path: String,
    percent: u8,
}

/// 115Crypt 目录名字节数上限（mkdir 被拒阈值：加密后 base64 > 255 字节）
const NAME_BYTES_LIMIT: usize = 175;

/// 115Crypt 文件名字节数上限（目录列表截断阈值：加密后 base64 > 512 字符→文件不可见）
const FILE_NAME_BYTES_LIMIT: usize = 383;

fn split_compress_lock() -> Arc<Mutex<()>> {
    SPLIT_COMPRESS_MUTEX.get_or_init(|| Arc::new(Mutex::new(()))).clone()
}

#[tauri::command]
pub async fn get_queue(queue_manager: State<'_, QueueManager>) -> Result<Vec<UploadTask>, String> {
    let queue = queue_manager.queue.read().await;
    Ok(queue.tasks.clone())
}

#[tauri::command]
pub async fn add_to_queue(
    queue_manager: State<'_, QueueManager>,
    file_path: String,
    alist_path: String,
) -> Result<AddToQueueResult, String> {
    log(&format!("添加文件到队列: file_path={}, alist_path={}", file_path, alist_path));
    let result = queue_manager
        .add_to_queue(file_path, alist_path)
        .await
        .map_err(|e| e.to_string())?;
    log(&format!("添加到队列完成: 共 {} 个任务, warning_count={}", result.tasks.len(), result.warnings.len()));
    Ok(result)
}

#[tauri::command]
pub async fn remove_from_queue(
    queue_manager: State<'_, QueueManager>,
    task_id: String,
) -> Result<(), String> {
    queue_manager
        .remove_from_queue(task_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn clear_queue(queue_manager: State<'_, QueueManager>) -> Result<(), String> {
    queue_manager
        .clear_queue()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_history(queue_manager: State<'_, QueueManager>) -> Result<Vec<UploadTask>, String> {
    Ok(queue_manager.get_history().await)
}

#[tauri::command]
pub async fn get_history_page(
    queue_manager: State<'_, QueueManager>,
    page: usize,
    page_size: usize,
    status_filter: Option<String>,
    search_text: Option<String>,
    sort_order: Option<String>,
) -> Result<HistoryPage, String> {
    let history = queue_manager.history.read().await;
    let all_records: Vec<UploadTask> = history.records.clone();
    drop(history);

    // 全量统计（不受过滤/搜索影响），供看板使用
    let stats = {
        use chrono::{TimeZone, Datelike};
        let completed: Vec<&UploadTask> = all_records.iter().filter(|t| t.status == TaskStatus::Completed).collect();
        let total_bytes: u64 = completed.iter().map(|t| t.file.size).sum();
        let now_local = chrono::Local::now();
        // end_time 为 UTC，统一转到本地时区后按本地日历对齐"今日/本月"
        let to_local = |t: &UploadTask| -> Option<chrono::DateTime<chrono::Local>> {
            t.end_time.map(|e| chrono::Local.from_utc_datetime(&e.naive_utc()))
        };
        let today_start = now_local.date_naive().and_hms_opt(0, 0, 0).unwrap();
        let month_start = chrono::NaiveDate::from_ymd_opt(now_local.year(), now_local.month(), 1)
            .unwrap_or(now_local.date_naive())
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let today_completed: Vec<&UploadTask> = completed.iter().copied()
            .filter(|t| matches!(to_local(t), Some(lt) if lt.naive_local() >= today_start))
            .collect();
        let today_count = today_completed.len();
        let today_bytes: u64 = today_completed.iter().map(|t| t.file.size).sum();
        let month_bytes: u64 = completed.iter()
            .filter(|t| matches!(to_local(t), Some(lt) if lt.naive_local() >= month_start))
            .map(|t| t.file.size)
            .sum();
        let total_duration: f64 = completed.iter().map(|t| t.duration.unwrap_or(0) as f64).sum();
        let avg_speed = if total_duration > 0.0 { total_bytes as f64 / total_duration } else { 0.0 };
        HistoryStats {
            total: all_records.len(),
            completed: completed.len(),
            failed: all_records.iter().filter(|t| t.status == TaskStatus::Failed).count(),
            total_bytes,
            today_count,
            today_bytes,
            month_bytes,
            avg_speed,
        }
    };

    let mut records: Vec<UploadTask> = all_records.clone();

    if let Some(ref filter) = status_filter {
        if filter != "all" {
            records.retain(|t| filter == "completed" && t.status == TaskStatus::Completed
                || filter == "failed" && t.status == TaskStatus::Failed);
        }
    }

    if let Some(ref text) = search_text {
        let q = text.trim().to_lowercase();
        if !q.is_empty() {
            records.retain(|t| t.file.name.to_lowercase().contains(&q));
        }
    }

    records.sort_by(|a, b| {
        let ta = a.end_time.unwrap_or(a.created_at);
        let tb = b.end_time.unwrap_or(b.created_at);
        if sort_order.as_deref() == Some("asc") { ta.cmp(&tb) } else { tb.cmp(&ta) }
    });

    let total = records.len();
    let page_size = page_size.max(1);
    let total_pages = (total + page_size - 1) / page_size;
    let start = page.saturating_sub(1) * page_size;
    let tasks: Vec<UploadTask> = records.into_iter().skip(start).take(page_size).collect();

    Ok(HistoryPage { tasks, total, page, page_size, total_pages, stats: Some(stats) })
}

#[tauri::command]
pub async fn resolve_history_task(
    queue_manager: State<'_, QueueManager>,
    task_id: String,
) -> Result<(), String> {
    let (mark, file_path) = {
        let mut history = queue_manager.history.write().await;
        let record = history
            .records
            .iter_mut()
            .find(|r| r.id == task_id)
            .ok_or_else(|| format!("历史记录不存在: {}", task_id))?;
        record.resolved = true;
        record.updated_at = chrono::Utc::now();
        let mark = record.upload_mark.clone();
        let file_path = record.file.path.clone();
        crate::utils::storage::Storage::save_history(&*history).map_err(|e| e.to_string())?;
        (mark, file_path)
    };
    log(&format!("历史记录已标记为已处理: task_id={}", task_id));

    // 手动处理完失败记录后文件夹批次可能已齐全，触发一次 delete- 标记检查（异步，不阻塞）
    if let Some(mark) = mark {
        crate::services::upload_scheduler::spawn_mark_uploaded(queue_manager.clone_inner(), mark, file_path);
    }
    Ok(())
}

#[tauri::command]
pub async fn clear_history(queue_manager: State<'_, QueueManager>) -> Result<(), String> {
    queue_manager
        .clear_history()
        .await
        .map_err(|e| e.to_string())
}

/// 批量重试结果统计
#[derive(Clone, serde::Serialize)]
pub struct RequeueFailedResult {
    pub requeued: u32,
    pub skipped_in_queue: u32,
    pub skipped_missing: u32,
}

/// 把失败的历史记录批量重新加入待上传队列（一键重试）。
/// 只处理本地文件仍存在的记录；已在队列（排队/上传中）的同路径任务自动跳过；
/// 历史记录保留不动，等重传任务完成后由同路径去重自然替换。
#[tauri::command]
pub async fn requeue_failed_history_tasks(
    queue_manager: State<'_, QueueManager>,
    task_ids: Option<Vec<String>>,
) -> Result<RequeueFailedResult, String> {
    let history = queue_manager.history.read().await;
    let failed: Vec<UploadTask> = history
        .records
        .iter()
        .filter(|r| {
            if r.status != TaskStatus::Failed || r.resolved {
                return false;
            }
            match &task_ids {
                Some(ids) => ids.iter().any(|id| id == &r.id),
                None => true,
            }
        })
        .cloned()
        .collect();
    drop(history);

    let mut result = RequeueFailedResult {
        requeued: 0,
        skipped_in_queue: 0,
        skipped_missing: 0,
    };
    if failed.is_empty() {
        return Ok(result);
    }

    let mut queue = queue_manager.queue.write().await;
    for record in failed {
        // 本地文件必须存在（磁盘已接回），否则重入队列只会再次失败
        if !std::path::Path::new(&record.file.path).exists() {
            result.skipped_missing += 1;
            continue;
        }
        let in_queue = queue.tasks.iter().any(|t| {
            (t.status == TaskStatus::Pending || t.status == TaskStatus::Uploading)
                && t.file.path == record.file.path
                && t.alist_path == record.alist_path
        });
        if in_queue {
            result.skipped_in_queue += 1;
            continue;
        }
        let mut task = record;
        task.id = uuid::Uuid::new_v4().to_string();
        task.status = TaskStatus::Pending;
        task.progress = 0.0;
        task.retry_count = 0;
        task.error = None;
        task.api_response = None;
        task.start_time = None;
        task.end_time = None;
        task.duration = None;
        task.speed = 0;
        task.updated_at = chrono::Utc::now();
        queue.tasks.push(task);
        result.requeued += 1;
    }
    if result.requeued > 0 {
        Storage::save_queue(&*queue).map_err(|e| e.to_string())?;
    }
    drop(queue);
    log(&format!(
        "批量重试失败记录: 重新入队 {} 条, 已在队列跳过 {} 条, 本地文件缺失跳过 {} 条",
        result.requeued, result.skipped_in_queue, result.skipped_missing
    ));
    Ok(result)
}

#[tauri::command]
pub async fn get_config() -> Result<AppConfig, String> {
    let config = Storage::load_config().map_err(|e| {
        log(&format!("读取磁盘配置失败: {}", e));
        e.to_string()
    })?;
    log(&format!("读取磁盘配置: base_url={}, username={}, has_token={}, password_length={}, auto_login={}, exe_path={}, kill_on_exit={}, last_alist_path={}", config.alist.base_url, config.alist.username, !config.alist.token.is_empty(), config.alist.password.len(), config.alist.auto_login, config.alist.exe_path, config.alist.kill_on_exit, config.upload.last_alist_path));
    Ok(config)
}

#[tauri::command]
pub async fn save_config(queue_manager: State<'_, QueueManager>, config: AppConfig) -> Result<(), String> {
    log(&format!("收到保存配置请求: base_url={}, username={}, has_token={}, password_length={}, auto_login={}, last_alist_path={}", config.alist.base_url, config.alist.username, !config.alist.token.is_empty(), config.alist.password.len(), config.alist.auto_login, config.upload.last_alist_path));
    queue_manager.save_config(config).await.map_err(|e| {
        log(&format!("保存配置失败: {}", e));
        e.to_string()
    })?;
    log("配置保存成功");
    crate::utils::log::log_config_snapshot("config_saved");
    Ok(())
}

#[tauri::command]
pub async fn start_upload(queue_manager: State<'_, QueueManager>) -> Result<(), String> {
    log("收到开始上传请求");
    let scheduler = 
        crate::services::upload_scheduler::UploadScheduler::new(queue_manager.inner().clone_inner());
    
    tokio::spawn(async move {
        scheduler.start_scheduler().await;
    });

    Ok(())
}

#[tauri::command]
pub fn get_is_uploading(queue_manager: State<'_, QueueManager>) -> bool {
    queue_manager.is_uploading()
}

#[tauri::command]
pub async fn pause_upload(queue_manager: State<'_, QueueManager>) -> Result<(), String> {
    queue_manager.set_stop_after_current(true);
    Ok(())
}

#[tauri::command]
pub async fn stop_after_current(queue_manager: State<'_, QueueManager>) -> Result<(), String> {
    queue_manager.set_stop_after_current(true);
    Ok(())
}

#[tauri::command]
pub async fn retry_upload(
    queue_manager: State<'_, QueueManager>,
    task_id: String,
) -> Result<(), String> {
    let mut queue = queue_manager.queue.write().await;
    if let Some(task) = queue.tasks.iter_mut().find(|t| t.id == task_id) {
        task.status = TaskStatus::Pending;
        task.retry_count = 0;
        task.error = None;
        task.progress = 0.0;
        task.updated_at = chrono::Utc::now();
    }
    
    crate::utils::storage::Storage::save_queue(&*queue)
        .map_err(|e| e.to_string())
}

/// 只上传队列中的指定任务（右键“只上传此文件”）。
#[tauri::command]
pub async fn upload_single_task(
    queue_manager: State<'_, QueueManager>,
    task_id: String,
) -> Result<(), String> {
    log(&format!("收到单文件上传请求: task_id={}", task_id));

    if queue_manager.is_uploading() {
        return Err("当前正在上传，请先停止队列后再单独上传".to_string());
    }

    // 先校验任务存在且处于待上传状态，便于前端即时拿到明确错误
    {
        let queue = queue_manager.queue.read().await;
        match queue.tasks.iter().find(|t| t.id == task_id) {
            Some(t) if t.status == TaskStatus::Pending => {}
            Some(_) => return Err("该任务不是待上传状态".to_string()),
            None => return Err("任务不存在".to_string()),
        }
    }

    let scheduler =
        crate::services::upload_scheduler::UploadScheduler::new(queue_manager.inner().clone_inner());
    let target_id = task_id.clone();
    tokio::spawn(async move {
        scheduler.start_single_task(target_id).await;
    });

    Ok(())
}

#[tauri::command]
pub async fn test_alist_connection(config: AppConfig) -> Result<bool, String> {
    log(&format!("收到测试连接请求: base_url={}, username={}, has_token={}", config.alist.base_url, config.alist.username, !config.alist.token.is_empty()));

    let client = AlistClient::new(config.alist.base_url, config.alist.token, config.alist.use_system_proxy);

    let result = client
        .test_connection()
        .await
        .map_err(|e| {
            log(&format!("测试连接异常: {}", e));
            e.to_string()
        })?;

    log(&format!("测试连接结果: {}", result));
    Ok(result)
}

#[tauri::command]
pub async fn get_file_info(path: String) -> Result<FileInfo, String> {
    let (size, name) = crate::utils::fs::get_file_info(&path)
        .await
        .map_err(|e| e.to_string())?;

    Ok(FileInfo { path, name, size, relative_path: None })
}

#[tauri::command]
pub async fn get_data_path() -> Result<String, String> {
    Ok(Storage::get_data_path()
        .to_string_lossy()
        .to_string())
}

#[tauri::command]
pub async fn get_log_dir() -> Result<String, String> {
    let mut path = dirs::data_local_dir()
        .ok_or_else(|| "无法获取本地数据目录".to_string())?;
    path.push("openlist-uploader");
    if !path.exists() {
        std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    }
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
pub async fn check_health(config: AppConfig) -> Result<bool, String> {
    log(&format!("收到服务健康检查请求: base_url={}", config.alist.base_url));

    let client = AlistClient::new(config.alist.base_url, config.alist.token, config.alist.use_system_proxy);

    let result = client
        .check_service_available()
        .await
        .map_err(|e| {
            log(&format!("服务健康检查异常: {}", e));
            e.to_string()
        })?;

    log(&format!("服务健康检查结果: {}", result));
    Ok(result)
}

#[tauri::command]
pub async fn alist_login(
    queue_manager: State<'_, QueueManager>,
    base_url: String,
    username: String,
    password: String,
) -> Result<String, String> {
    let normalized_base_url = base_url.trim_end_matches('/').to_string();
    log(&format!("开始 Alist 登录流程: base_url={}, username={}, password_length={}", normalized_base_url, username, password.len()));

    if normalized_base_url.is_empty() {
        log("Alist 登录失败: 服务地址为空");
        return Err("服务地址不能为空".to_string());
    }
    if username.trim().is_empty() {
        log("Alist 登录失败: 用户名为空");
        return Err("用户名不能为空".to_string());
    }
    if password.is_empty() {
        log("Alist 登录失败: 密码为空");
        return Err("密码不能为空".to_string());
    }

    let config = queue_manager.config.read().await;
    let use_proxy = config.alist.use_system_proxy;
    drop(config);

    let client = AlistClient::new(normalized_base_url.clone(), String::new(), use_proxy);

    let token = client
        .login(&username, &password)
        .await
        .map_err(|e| {
            log(&format!("Alist 登录请求失败: base_url={}, username={}, error={}", normalized_base_url, username, e));
            e.to_string()
        })?;

    log(&format!("Alist 登录成功: username={}, token_length={}", username, token.len()));

    let mut config = Storage::load_config().map_err(|e| {
        log(&format!("读取配置失败，无法保存登录信息: {}", e));
        e.to_string()
    })?;

    config.alist.base_url = normalized_base_url.clone();
    config.alist.token = token.clone();
    config.alist.username = username.clone();
    config.alist.password = password;

    queue_manager.save_config(config.clone()).await.map_err(|e| {
        log(&format!("保存登录配置失败: base_url={}, username={}, has_token={}, error={}", normalized_base_url, username, !token.is_empty(), e));
        e.to_string()
    })?;

    log(&format!("登录配置已持久化: base_url={}, username={}, has_token={}, password_length={}", normalized_base_url, username, !token.is_empty(), config.alist.password.len()));
    Ok(token)
}

#[tauri::command]
pub async fn write_client_log(message: String) -> Result<(), String> {
    log(&format!("前端事件: {}", message));
    Ok(())
}

#[tauri::command]
pub async fn test_notification(config: NotificationConfig) -> Result<(), String> {
    log(&format!("收到测试通知请求: channels={:?}, has_webhook={}", config.channels, !config.webhook_url.is_empty()));

    if config.webhook_url.trim().is_empty() {
        return Err("Webhook URL 不能为空".to_string());
    }
    if config.channels.is_empty() {
        return Err("未配置通知渠道".to_string());
    }

    crate::services::upload_scheduler::UploadScheduler::test_notification(&config)
        .await
        .map_err(|e| {
            log(&format!("发送测试通知失败: {}", e));
            e
        })?;

    log("测试通知发送成功");
    Ok(())
}

#[tauri::command]
pub async fn get_blocked_files(
    queue_manager: State<'_, QueueManager>,
) -> Result<Vec<BlockedFileView>, String> {
    let data = crate::utils::storage::Storage::load_blocked_files().map_err(|e| e.to_string())?;
    let block_files_over_5gb = queue_manager.config.read().await.upload.block_files_over_5gb;
    let records = data
        .records
        .into_iter()
        .map(|record| {
            let current_reasons = revalidate_blocked_record(&record, block_files_over_5gb);
            let file_exists = std::path::Path::new(&record.file_path).exists();
            BlockedFileView {
                still_blocked: !current_reasons.is_empty(),
                current_reasons,
                file_exists,
                record,
            }
        })
        .collect();
    Ok(records)
}

#[tauri::command]
pub async fn requeue_blocked_file(
    queue_manager: State<'_, QueueManager>,
    file_path: String,
    target_path: String,
    is_directory: bool,
) -> Result<AddToQueueResult, String> {
    if target_path.trim().is_empty() {
        return Err("拦截记录缺少 OpenList 目标路径，无法重新入队".to_string());
    }

    // 文件夹记录保存的是“目标父目录/文件夹名”，而 add_to_queue 会再次拼接本地文件夹名。
    let actual_is_directory = is_directory || std::path::Path::new(&file_path).is_dir();
    let enqueue_target = if actual_is_directory {
        let trimmed = target_path.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(pos) => trimmed[..pos].to_string(),
        }
    } else {
        target_path.clone()
    };

    let result = queue_manager
        .add_to_queue(file_path.clone(), enqueue_target)
        .await
        .map_err(|e| e.to_string())?;

    let was_queued_or_duplicate = !result.tasks.is_empty()
        || result
            .warnings
            .iter()
            .any(|warning| warning.contains("已在队列中"));
    if !was_queued_or_duplicate {
        let message = if result.warnings.is_empty() {
            "重新入队未产生新任务".to_string()
        } else {
            result.warnings.join("\n")
        };
        return Err(message);
    }

    let mut data = crate::utils::storage::Storage::load_blocked_files().map_err(|e| e.to_string())?;
    let before = data.records.len();
    let removed_file_path = file_path.as_str();
    let removed_target_path = target_path.as_str();
    data.records.retain(|record| {
        record.resolved
            || record.file_path != removed_file_path
            || record.target_path != removed_target_path
    });
    if data.records.len() != before {
        crate::utils::storage::Storage::save_blocked_files(&data).map_err(|e| e.to_string())?;
        log(&format!(
            "误拦截记录已重新入队并移除: path={}, target={}, removed={}",
            file_path,
            target_path,
            before - data.records.len()
        ));
    }

    Ok(result)
}

#[tauri::command]
pub async fn remove_blocked_file(index: usize) -> Result<(), String> {
    let mut data = crate::utils::storage::Storage::load_blocked_files().map_err(|e| e.to_string())?;
    if index < data.records.len() {
        data.records.remove(index);
        crate::utils::storage::Storage::save_blocked_files(&data).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn resolve_blocked_file(index: usize) -> Result<(), String> {
    let mut data = crate::utils::storage::Storage::load_blocked_files().map_err(|e| e.to_string())?;
    if index < data.records.len() {
        data.records[index].resolved = true;
        crate::utils::storage::Storage::save_blocked_files(&data).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn clear_blocked_files() -> Result<(), String> {
    crate::utils::storage::Storage::save_blocked_files(&crate::models::BlockedFileData::default()).map_err(|e| e.to_string())?;
    Ok(())
}

/// 待清理项单条操作结果
#[derive(Clone, serde::Serialize)]
pub struct CleanupItemResult {
    pub id: String,
    pub success: bool,
    pub message: String,
}

#[tauri::command]
pub async fn get_cleanup_list() -> Result<Vec<CleanupRecord>, String> {
    let data = Storage::load_cleanup_records().map_err(|e| e.to_string())?;
    Ok(data
        .records
        .into_iter()
        .filter(|r| r.status == CleanupStatus::Pending)
        .collect())
}

/// 将待清理项移入系统回收站（可恢复）。单条失败不中断，逐条返回结果。
#[tauri::command]
pub async fn cleanup_items(ids: Vec<String>) -> Result<Vec<CleanupItemResult>, String> {
    let mut data = Storage::load_cleanup_records().map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for id in &ids {
        let Some(record) = data
            .records
            .iter_mut()
            .find(|r| &r.id == id && r.status == CleanupStatus::Pending)
        else {
            continue;
        };
        let path = record.path.clone();
        if !std::path::Path::new(&path).exists() {
            record.status = CleanupStatus::Cleaned;
            record.cleaned_at = Some(chrono::Utc::now());
            log(&format!("待清理项路径已不存在，视为已清理: {}", path));
            results.push(CleanupItemResult {
                id: id.clone(),
                success: true,
                message: "路径已不存在，视为已清理".to_string(),
            });
            continue;
        }
        match trash::delete(&path) {
            Ok(_) => {
                log(&format!("已移入回收站: {}", path));
                record.status = CleanupStatus::Cleaned;
                record.cleaned_at = Some(chrono::Utc::now());
                results.push(CleanupItemResult {
                    id: id.clone(),
                    success: true,
                    message: String::new(),
                });
            }
            Err(e) => {
                let msg = format!("移入回收站失败（可能被其他程序占用）: {}", e);
                log(&format!("{}: {}", msg, path));
                results.push(CleanupItemResult {
                    id: id.clone(),
                    success: false,
                    message: msg,
                });
            }
        }
    }
    Storage::save_cleanup_records(&data).map_err(|e| e.to_string())?;
    Ok(results)
}

#[tauri::command]
pub async fn dismiss_cleanup_item(id: String) -> Result<(), String> {
    let mut data = Storage::load_cleanup_records().map_err(|e| e.to_string())?;
    if let Some(record) = data.records.iter_mut().find(|r| r.id == id) {
        record.status = CleanupStatus::Dismissed;
        log(&format!("已忽略待清理项: {}", record.path));
    }
    Storage::save_cleanup_records(&data).map_err(|e| e.to_string())?;
    Ok(())
}

/// 为未标记的待清理项补加 delete- 前缀（批次完成时被占用等导致未标记的场景）
#[tauri::command]
pub async fn retry_mark_cleanup_item(id: String) -> Result<String, String> {
    let mut data = Storage::load_cleanup_records().map_err(|e| e.to_string())?;
    let mut outcome: Result<String, String> = Err("待清理项不存在或已处理".to_string());
    if let Some(record) = data
        .records
        .iter_mut()
        .find(|r| r.id == id && r.status == CleanupStatus::Pending)
    {
        match crate::utils::fs::mark_uploaded_delete_prefix(&record.path) {
            Ok(new_path) => {
                log(&format!("已标记上传完成(可删除): {} -> {}", record.path, new_path));
                record.path = new_path.clone();
                record.marked = true;
                outcome = Ok(new_path);
            }
            Err(e) => {
                outcome = Err(e.to_string());
            }
        }
    }
    Storage::save_cleanup_records(&data).map_err(|e| e.to_string())?;
    outcome
}

#[tauri::command]
pub async fn alist_list_dir(config: AppConfig, path: String) -> Result<String, String> {
    log(&format!("收到 Alist 目录列表请求: base_url={}, username={}, has_token={}, path={}", config.alist.base_url, config.alist.username, !config.alist.token.is_empty(), path));
    let client = AlistClient::new(config.alist.base_url, config.alist.token, config.alist.use_system_proxy);
    
    let items = client
        .list_directory(&path)
        .await
        .map_err(|e| {
            log(&format!("Alist 目录列表失败: path={}, error={}", path, e));
            e.to_string()
        })?;
    
    log(&format!("Alist 目录列表成功: path={}, item_count={}", path, items.len()));
    serde_json::to_string(&items).map_err(|e| {
        log(&format!("序列化 Alist 目录列表失败: path={}, error={}", path, e));
        e.to_string()
    })
}

#[tauri::command]
pub async fn alist_mkdir(config: AppConfig, path: String) -> Result<(), String> {
    log(&format!("收到 Alist 创建目录请求: base_url={}, path={}", config.alist.base_url, path));
    let client = AlistClient::new(config.alist.base_url, config.alist.token, config.alist.use_system_proxy);

    client
        .mkdir(&path)
        .await
        .map_err(|e| {
            log(&format!("Alist 创建目录失败: path={}, error={}", path, e));
            e.to_string()
        })?;

    log(&format!("Alist 创建目录成功: path={}", path));
    Ok(())
}

#[tauri::command]
pub async fn get_shutdown_state(
    queue_manager: State<'_, QueueManager>,
) -> Result<Option<String>, String> {
    let deadline = queue_manager.get_shutdown_deadline().await;
    Ok(deadline.map(|d| d.to_rfc3339()))
}

#[tauri::command]
pub async fn cancel_shutdown(
    queue_manager: State<'_, QueueManager>,
) -> Result<(), String> {
    match std::process::Command::new("shutdown")
        .args(["/a"])
        .spawn()
    {
        Ok(_) => {
            queue_manager.clear_shutdown_deadline().await;
            log("已取消定时关机");
            Ok(())
        }
        Err(e) => {
            log(&format!("取消关机失败: {}", e));
            Err(e.to_string())
        }
    }
}

#[tauri::command]
pub async fn open_file_location(file_path: String) -> Result<(), String> {
    let path = std::path::Path::new(&file_path);
    if !path.exists() {
        return Err(format!("文件不存在: {}", file_path));
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .args(["/select,", &file_path])
            .spawn()
            .map_err(|e| {
                log(&format!("打开文件所在目录失败: path={}, error={}", file_path, e));
                e.to_string()
            })?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &file_path])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "linux")]
    {
        let parent = path.parent().unwrap_or(std::path::Path::new("."));
        std::process::Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    log(&format!("已打开文件所在目录: {}", file_path));
    Ok(())
}

#[tauri::command]
pub async fn test_start_alist(queue_manager: State<'_, QueueManager>) -> Result<String, String> {
    use std::process::Command;

    let config = queue_manager.config.read().await;
    let exe_path = config.alist.exe_path.clone();
    let base_url = config.alist.base_url.clone();
    let run_in_background = config.alist.run_in_background;
    drop(config);

    log(&format!("测试启动 Alist: exe_path='{}'", exe_path));

    if exe_path.is_empty() {
        let msg = "OpenList 路径未配置，请先在设置页填写";
        log(msg);
        return Err(msg.to_string());
    }

    let path = std::path::Path::new(&exe_path);
    if !path.exists() {
        let msg = format!("文件不存在: {}，请检查路径是否正确", exe_path);
        log(&msg);
        return Err(msg);
    }

    // 使用 openlist.exe 所在目录作为工作目录，确保读到原有的 data/config.json
    let working_dir = path.parent().map(|p| p.to_path_buf());

    // 先检测是否已在运行
    let already_running = reqwest::Client::new()
        .get(format!("{}/ping", base_url.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);

    if already_running {
        let msg = format!("OpenList 已在运行 ({} 返回 pong)", base_url);
        log(&msg);
        return Ok(msg);
    }

    log(&format!("尝试启动: {} server (working_dir={:?})", exe_path, working_dir));
    let mut cmd = Command::new(&exe_path);
    cmd.arg("server");
    if let Some(ref dir) = working_dir {
        cmd.current_dir(dir);
    }
    if run_in_background {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }
    match cmd.spawn() {
        Ok(child) => {
            let pid = child.id();
            *crate::ALIST_CHILD_PID.lock().unwrap() = Some(pid);
            *crate::ALIST_EXE_PATH.lock().unwrap() = Some(exe_path.clone());
            let msg = format!("OpenList 进程已启动, pid={}", pid);
            log(&msg);

            // 轮询检测是否启动成功，最多等 30 秒
            let mut healthy = false;
            for i in 1..=30 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                healthy = reqwest::Client::new()
                    .get(format!("{}/ping", base_url.trim_end_matches('/')))
                    .timeout(std::time::Duration::from_secs(3))
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                if healthy {
                    let msg2 = format!("OpenList 启动成功，{} 已就绪 (pid={}, 等待 {}s)", base_url, pid, i);
                    log(&msg2);
                    return Ok(msg2);
                }
                log(&format!("等待 Alist 就绪: {}/s", i));
            }

            let msg2 = format!("进程已启动 (pid={})，但 {} 30 秒内未就绪，请检查 OpenList 配置或端口", pid, base_url);
            log(&msg2);
            Ok(msg2)
        }
        Err(e) => {
            let msg = format!("启动 OpenList 失败: {}", e);
            log(&msg);
            Err(msg)
        }
    }
}

#[tauri::command]
pub async fn check_update_no_proxy(app: tauri::AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;

    log("检查更新（不走系统代理）");

    let update = app
        .updater_builder()
        .no_proxy()
        .build()
        .map_err(|e| {
            log(&format!("构建 updater 失败: {}", e));
            e.to_string()
        })?
        .check()
        .await
        .map_err(|e| {
            log(&format!("检查更新失败: {}", e));
            e.to_string()
        })?;

    match update {
        Some(update) => {
            log(&format!("发现新版本: {} (当前: {})", update.version, update.current_version));
            Ok(Some(update.version))
        }
        None => {
            log("已是最新版本");
            Ok(None)
        }
    }
}

#[tauri::command]
pub async fn download_and_install_update_no_proxy(app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;

    log("下载并安装更新（不走系统代理）");

    let update = app
        .updater_builder()
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| {
            log(&format!("获取更新失败: {}", e));
            e.to_string()
        })?;

    let Some(update) = update else {
        return Err("已是最新版本".to_string());
    };

    log(&format!("下载更新: version={}", update.version));
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| {
            log(&format!("安装更新失败: {}", e));
            e.to_string()
        })?;

    log("更新已安装，即将重启");
    app.restart();
}

#[tauri::command]
pub async fn set_autostart(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;

    let autostart_manager = app.autolaunch();

    if enabled {
        // 强制刷新：先 disable 再 enable，确保注册表路径与当前 exe 一致
        // （改名升级后旧路径残留会导致自启动静默失败）
        let was_enabled = autostart_manager.is_enabled().unwrap_or(false);
        if was_enabled {
            let _ = autostart_manager.disable();
        }
        autostart_manager.enable().map_err(|e| {
            log(&format!("开启开机自启失败: {}", e));
            e.to_string()
        })?;
        log(&format!("开机自启已开启（was_enabled={}，注册表路径已刷新）", was_enabled));
    } else {
        if autostart_manager.is_enabled().unwrap_or(false) {
            autostart_manager.disable().map_err(|e| {
                log(&format!("关闭开机自启失败: {}", e));
                e.to_string()
            })?;
            log("开机自启已关闭");
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn is_autostart_enabled(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    Ok(app.autolaunch().is_enabled().unwrap_or(false))
}

#[tauri::command]
pub async fn log_sync_login(config: LogSyncConfig) -> Result<String, String> {
    log(&format!("日志同步登录: base_url={}, username={}", config.base_url, config.username));

    if config.base_url.is_empty() {
        return Err("日志Alist服务地址不能为空".to_string());
    }
    if config.username.is_empty() {
        return Err("用户名不能为空".to_string());
    }
    if config.password.is_empty() {
        return Err("密码不能为空".to_string());
    }

    let client = crate::services::log_sync::LogSyncClient::new(&config);
    let token = client
        .login(&config.username, &config.password)
        .await
        .map_err(|e| {
            log(&format!("日志同步登录失败: base_url={}, error={}", config.base_url, e));
            e
        })?;

    let mut full_config = Storage::load_config().map_err(|e| e.to_string())?;
    full_config.log_sync.token = token.clone();
    full_config.log_sync.base_url = config.base_url.clone();
    full_config.log_sync.username = config.username.clone();
    full_config.log_sync.password = config.password.clone();
    Storage::save_config(&full_config).map_err(|e| e.to_string())?;

    log(&format!("日志同步登录成功，token已保存: base_url={}", config.base_url));
    Ok(token)
}

#[tauri::command]
pub async fn sync_logs(config: LogSyncConfig) -> Result<LogSyncResult, String> {
    log(&format!("手动同步日志: base_url={}, target_path={}", config.base_url, config.target_path));

    let result = crate::services::log_sync::sync_logs(&config).await;
    log(&format!("日志同步结果: total={}, success={}, failed={}", result.total, result.success, result.failed));
    Ok(result)
}

#[tauri::command]
pub async fn get_local_log_files() -> Result<Vec<LocalLogFileInfo>, String> {
    Ok(crate::services::log_sync::get_local_log_files())
}

/// 清理分卷压缩输出目录（<file_name>-dir/），删除整个目录及其内容。
/// 用于检测到旧产物后一键清理，以便重新压缩。
#[tauri::command]
pub async fn clean_split_compress_output(file_path: String) -> Result<String, String> {
    use std::path::Path;

    let src_path = Path::new(&file_path);
    let file_name = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let parent_dir = src_path.parent().ok_or("无法获取源文件父目录")?;
    let out_dir = parent_dir.join(format!("{}-dir", file_name));

    if !out_dir.exists() {
        return Ok(format!("输出目录不存在，无需清理: {}", out_dir.display()));
    }

    // 列出即将删除的 .rar 文件数
    let part_count = std::fs::read_dir(&out_dir)
        .map(|entries| entries.filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".rar")).count())
        .unwrap_or(0);

    std::fs::remove_dir_all(&out_dir)
        .map_err(|e| format!("删除输出目录失败: {}, error={}", out_dir.display(), e))?;

    let msg = format!("已清理分卷压缩输出目录: {} (删除 {} 个 .rar 文件)", out_dir.display(), part_count);
    log(&msg);
    Ok(msg)
}

#[tauri::command]
pub async fn split_compress_file(
    app: tauri::AppHandle,
    queue_manager: State<'_, QueueManager>,
    file_path: String,
) -> Result<String, String> {
    use std::path::Path;
    use std::io::Read;

    let config = queue_manager.config.read().await;
    let rar_path = config.upload.rar_path.clone();
    let volume_mb = config.upload.split_volume_mb;
    let delete_source = config.upload.delete_source_after_compress;
    drop(config);

    log(&format!("开始分卷压缩: file_path={}, rar={}, volume={}MB", file_path, rar_path, volume_mb));

    // 串行锁：等待其他压缩任务完成（排队执行，不并发）
    let lock_arc = split_compress_lock();
    let _lock = lock_arc.lock().await;
    log(&format!("获得压缩串行锁，开始压缩: {}", file_path));
    let _ = app.emit("compress_started", CompressEvent { file_path: file_path.clone(), percent: 0 });

    // 检查 rar.exe 是否存在
    if !Path::new(&rar_path).exists() {
        let msg = format!("找不到 WinRAR: {}，请在设置页配置 rar.exe 路径", rar_path);
        log(&msg);
        return Err(msg);
    }

    // 检查源文件是否存在
    let src_path = Path::new(&file_path);
    if !src_path.exists() {
        return Err(format!("文件不存在: {}", file_path));
    }

    let file_name = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let file_stem = src_path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let parent_dir = src_path.parent().ok_or("无法获取源文件父目录")?;

    // 输出目录：源文件旁/完整文件名-dir/
    let out_dir = parent_dir.join(format!("{}-dir", file_name));

    // 检测输出目录是否已有 .rar 分卷文件——若有，说明该文件此前已分卷压缩过，
    // 再次 rar a 会向同一目录写入，导致分卷损坏/产物异常累积（如6GB源文件压出9GB）。
    // 拒绝重复压缩，要求用户先清理旧产物或使用"改名重传"。
    if out_dir.exists() {
        let existing_parts: Vec<String> = std::fs::read_dir(&out_dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                    .filter(|name| name.ends_with(".rar"))
                    .collect()
            })
            .unwrap_or_default();
        if !existing_parts.is_empty() {
            let msg = format!(
                "输出目录已存在 {} 个 .rar 分卷文件，疑似此前压缩产物:\n{}\n请先删除该目录或对拦截记录使用改名重传，不要重复分卷压缩。",
                existing_parts.len(),
                existing_parts.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n")
            );
            log(&msg);
            return Err(msg);
        }
    }

    if !out_dir.exists() {
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("创建输出目录失败: {}", e))?;
    }

    let rar_base = out_dir.join(format!("{}.rar", file_stem));

    // rar a -v2000m -m1 -ep "输出\文件名.rar" "源文件"
    // -ep: 排除所有路径，压缩包内只保留文件名，解压后直接是文件不带目录层级
    let volume_arg = format!("-v{}m", volume_mb);

    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let mut cmd = std::process::Command::new(&rar_path);
    cmd.arg("a")
        .arg(&volume_arg)
        .arg("-m1")
        .arg("-ep")
        .arg(&rar_base)
        .arg(&file_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // stdin 置空：rar 弹出确认提示（如磁盘空间不足的重试提示、覆盖确认）时立即收到 EOF 而退出，
        // 而不是永久等待键盘输入导致压缩卡死
        .stdin(std::process::Stdio::null());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    log(&format!("执行分卷压缩: rar={} args=a {} -m1 -ep {} {}", rar_path, volume_arg, rar_base.display(), file_path));

    // 压缩前诊断：rar.exe 元信息、rarreg.key 是否存在、输出目录是否已存在、源文件大小
    {
        let rar_meta = std::fs::metadata(&rar_path);
        let rarreg = std::path::Path::new(&rar_path).with_file_name("rarreg.key");
        let src_meta = std::fs::metadata(&file_path);
        log(&format!(
            "压缩前诊断: rar_exists={}, rar_size={:?}, rar_modified={:?}, rarreg_exists={}, out_dir_exists={}, src_exists={}, src_size={:?}",
            rar_meta.is_ok(),
            rar_meta.as_ref().ok().map(|m| m.len()),
            rar_meta.as_ref().ok().and_then(|m| m.modified().ok()),
            std::path::Path::new(&rarreg).exists(),
            out_dir.exists(),
            src_meta.is_ok(),
            src_meta.as_ref().ok().map(|m| m.len()),
        ));
    }

    let mut child = cmd.spawn()
        .map_err(|e| format!("启动 rar.exe 失败: {}", e))?;

    // 逐字符读取 stdout，解析百分比（保留原始字节用于 GBK 解码，避免 from_utf8_lossy 丢失中文）
    let mut stdout = child.stdout.take().ok_or("无法获取 rar stdout")?;
    let mut stderr = child.stderr.take().ok_or("无法获取 rar stderr")?;
    let mut stdout_bytes: Vec<u8> = Vec::new();
    let mut line_buf = String::new();
    let mut buf = [0u8; 4096];
    // stderr 由独立线程读取，避免 rar 同时写满 stdout/stderr 管道时互相阻塞死锁
    let stderr_handle = std::thread::spawn(move || {
        let mut sbuf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr, &mut sbuf);
        sbuf
    });
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                stdout_bytes.extend_from_slice(&buf[..n]);
                let chunk = String::from_utf8_lossy(&buf[..n]);
                line_buf.push_str(&chunk);
                // rar 用 \r 刷新进度，按 \r 和 \n 分割
                while let Some(pos) = line_buf.find(|c| c == '\r' || c == '\n') {
                    let line = line_buf[..pos].trim().to_string();
                    if !line.is_empty() {
                        if let Some(pct) = parse_rar_progress(&line) {
                            let _ = app.emit("compress_progress", CompressEvent { file_path: file_path.clone(), percent: pct });
                            log(&format!("压缩进度: {}%", pct));
                        } else {
                            // 非进度行实时记录：rar 的提示/错误文本（如磁盘空间不足）立刻可见，
                            // 不再等到进程退出后才输出
                            log(&format!("rar 实时输出: {}", line));
                        }
                    }
                    line_buf = line_buf[pos+1..].to_string();
                }
            }
            Err(e) => {
                log(&format!("读取 rar stdout 失败: {}", e));
                break;
            }
        }
    }

    // 等待 stderr 读取线程完成
    let stderr_bytes: Vec<u8> = stderr_handle.join().unwrap_or_default();

    let status = child.wait()
        .map_err(|e| format!("等待 rar.exe 结束失败: {}", e))?;

    // 最终进度 100%
    let _ = app.emit("compress_progress", CompressEvent { file_path: file_path.clone(), percent: 100 });

    // GBK 解码 rar 输出（rar.exe 在中文 Windows 输出 GBK 编码）
    let stdout_gbk = String::from_utf8(stdout_bytes.clone()).unwrap_or_else(|_| {
        // 不是合法 UTF-8，尝试 GBK 解码
        decode_gbk(&stdout_bytes)
    });
    let stderr_gbk = String::from_utf8(stderr_bytes.clone()).unwrap_or_else(|_| {
        decode_gbk(&stderr_bytes)
    });

    if !stdout_gbk.is_empty() {
        log(&format!("rar stdout (GBK):\n{}", stdout_gbk));
    }
    if !stderr_gbk.is_empty() {
        log(&format!("rar stderr (GBK):\n{}", stderr_gbk));
    }

    if !status.success() {
        let code = status.code().unwrap_or(-1);
        // 失败时额外输出 hex 转储，便于离线分析编码问题
        log(&format!("rar stdout hex: {}", hex_dump(&stdout_bytes)));
        log(&format!("rar stderr hex: {}", hex_dump(&stderr_bytes)));
        let msg = format!("rar.exe 返回错误码 {}: {}", code, stderr_gbk);
        log(&msg);
        return Err(msg);
    }

    // 列出生成的分卷文件
    let mut parts: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&out_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".rar") {
                    parts.push(name.to_string());
                }
            }
        }
    }
    parts.sort();

    let out_dir_str = out_dir.to_string_lossy().to_string();
    log(&format!("分卷压缩完成: file={}, out_dir={}, parts={:?}", file_name, out_dir_str, parts));

    // 压缩成功后删除原文件（受设置开关控制）
    if delete_source {
        match std::fs::remove_file(&file_path) {
            Ok(_) => log(&format!("分卷压缩后已删除原文件: {}", file_path)),
            Err(e) => log(&format!("分卷压缩后删除原文件失败: {}, error={}", file_path, e)),
        }
    }

    // 检测产物名称是否超长，超长则自动改名：
    // - 文件夹名（xxx-dir）超过 175 字节（目录名限制）
    // - 任一生成的 .partN.rar 分卷文件名超过 383 字节（文件名限制）
    let folder_name_too_long = check_name_too_long(&out_dir_str);
    let part_name_too_long = parts.iter().any(|p| p.len() > FILE_NAME_BYTES_LIMIT);
    let mut final_dir = out_dir_str.clone();
    if folder_name_too_long || part_name_too_long {
        log(&format!(
            "检测到分卷压缩产物名称超长，自动改名 (folder_too_long={}, part_too_long={}): {}",
            folder_name_too_long, part_name_too_long, out_dir_str
        ));
        match rename_blocked_folder_inner(&out_dir_str) {
            Ok(renamed) => {
                log(&format!("分卷压缩产物自动改名完成: {} -> {}", out_dir_str, renamed));
                final_dir = renamed;
            }
            Err(e) => {
                log(&format!("分卷压缩产物自动改名失败: {}, 返回原名", e));
            }
        }
    }

    Ok(final_dir)
}

/// 检查路径中是否有任何一段超过 175 字节
fn check_name_too_long(path: &str) -> bool {
    for segment in path.replace('\\', "/").split('/').filter(|s| !s.is_empty()) {
        if segment.len() > NAME_BYTES_LIMIT {
            return true;
        }
    }
    false
}

/// 按字节限制截断字符串，不截断到 UTF-8 字符中间
fn truncate_to_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut result = String::new();
    for ch in s.chars() {
        if result.len() + ch.len_utf8() > max_bytes {
            break;
        }
        result.push(ch);
    }
    result
}

/// 将超长名称的分卷文件夹重命名为短名，创建 TXT 存根，重命名内部 part 文件
fn rename_blocked_folder_inner(folder_path: &str) -> Result<String, String> {
    use std::path::Path;
    use std::io::Write;

    let src_path = Path::new(folder_path);
    if !src_path.exists() || !src_path.is_dir() {
        return Err(format!("文件夹不存在或不是目录: {}", folder_path));
    }

    let original_name = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();
    let original_bytes = original_name.len();
    let parent_dir = src_path.parent().ok_or("无法获取父目录")?;

    const DIR_SUFFIX: &str = "-dir";

    // 先收集内部 part 文件列表（重命名文件夹前），并反推基础名上限：
    // 文件夹名 = base + "-dir" ≤ 175（目录名限制）；分卷名 = base + ".partN.rar" ≤ 383（文件名限制）
    // 取两者更紧的限制，保证目录名和文件名都在各自限制内
    let mut part_files: Vec<(std::path::PathBuf, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(src_path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".rar") {
                    part_files.push((path, name.to_string()));
                }
            }
        }
    }
    let longest_part_suffix = part_files
        .iter()
        .filter_map(|(_, name)| extract_part_suffix(name).map(|s| s.len()))
        .max()
        .unwrap_or(0);
    // 目录名限制: base + "-dir"(4) ≤ 175 → base ≤ 171
    // 文件名限制: base + ".partN.rar"(longest_part_suffix) ≤ 383 → base ≤ 383 - longest_part_suffix
    // 取两者更紧的
    let max_base_bytes = (NAME_BYTES_LIMIT - DIR_SUFFIX.len())
        .min(FILE_NAME_BYTES_LIMIT - longest_part_suffix);

    let base_name = if original_name.ends_with("-dir") {
        original_name[..original_name.len() - DIR_SUFFIX.len()].to_string()
    } else {
        original_name.clone()
    };

    let truncated = truncate_to_bytes(&base_name, max_base_bytes);
    let new_name = format!("{}{}", truncated, DIR_SUFFIX);
    let new_path = parent_dir.join(&new_name);

    if new_path == *src_path {
        return Err("新名称与原名称相同，无需改名".into());
    }

    // 如果目标已存在，加序号
    let mut final_path = new_path.clone();
    let mut suffix = 1;
    while final_path.exists() {
        let suf_name = format!("{}-{}{}", truncated, suffix, DIR_SUFFIX);
        final_path = parent_dir.join(&suf_name);
        suffix += 1;
    }
    let final_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&new_name)
        .to_string();

    // 创建 TXT 存根（在原文件夹内）
    let txt_path = src_path.join("原名.txt");
    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let txt_content = format!(
        "原始文件名: {}\n原始字节数: {} 字节\n改名原因: 超过 115Crypt 加密驱动名称限制（目录名 175 字节 / 文件名 383 字节）\n新文件夹名: {}\n改名时间: {}\n源路径: {}",
        original_name, original_bytes, final_name, timestamp, folder_path
    );
    match std::fs::File::create(&txt_path) {
        Ok(mut f) => {
            let _ = f.write_all(txt_content.as_bytes());
            log(&format!("已创建改名存根: {}", txt_path.display()));
        }
        Err(e) => {
            log(&format!("创建改名存根失败: {}", e));
        }
    }

    // 重命名 part 文件（先重命名内部文件，再重命名文件夹）
    // part 文件名格式：base + ".partN.rar"，需要确保总长 ≤ 175 字节
    let new_base = if final_name.ends_with("-dir") {
        final_name[..final_name.len() - DIR_SUFFIX.len()].to_string()
    } else {
        final_name.clone()
    };

    for (path, name) in &part_files {
        if let Some(part_suffix) = extract_part_suffix(name) {
            // part_suffix 如 ".part1.rar"（约 10-11 字节，含前导点），需要 base + part_suffix ≤ 383（文件名限制）
            let max_part_base = FILE_NAME_BYTES_LIMIT - part_suffix.len();
            let part_base = truncate_to_bytes(&new_base, max_part_base);
            let new_file_name = format!("{}{}", part_base, part_suffix);
            let new_file_path = src_path.join(&new_file_name);
            if let Err(e) = std::fs::rename(path, &new_file_path) {
                log(&format!("重命名 part 文件失败: {} -> {}, error={}", name, new_file_name, e));
            } else {
                log(&format!("重命名 part 文件: {} -> {}", name, new_file_name));
            }
        }
    }

    // 重命名文件夹
    std::fs::rename(src_path, &final_path).map_err(|e| format!("重命名文件夹失败: {}", e))?;
    log(&format!("文件夹已重命名: {} -> {}", folder_path, final_path.display()));

    Ok(final_path.to_string_lossy().to_string())
}

/// 将超长名称的分卷文件夹重命名为短名（Tauri 命令入口）
#[tauri::command]
pub async fn rename_blocked_folder(
    folder_path: String,
) -> Result<String, String> {
    rename_blocked_folder_inner(&folder_path)
}

/// 将单个超长名称文件放入短名目录，保留原名存根后返回目录路径
#[tauri::command]
pub async fn rename_blocked_file(file_path: String) -> Result<String, String> {
    use std::io::Write;
    use std::path::Path;

    let src_path = Path::new(&file_path);
    if !src_path.exists() || !src_path.is_file() {
        return Err(format!("文件不存在或不是文件: {}", file_path));
    }

    let original_name = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();
    let original_bytes = original_name.len();
    let parent_dir = src_path.parent().ok_or("无法获取父目录")?;

    const DIR_SUFFIX: &str = "-dir";
    let (stem, extension) = match original_name.rfind('.') {
        Some(pos) if pos > 0 => (&original_name[..pos], &original_name[pos..]),
        _ => (original_name.as_str(), ""),
    };

    // 目录名 = base + "-dir" ≤ 175（目录名限制）；文件名 = base + extension ≤ 383（文件名限制）
    // 取两者更紧的：base ≤ min(175 - 4, 383 - extension.len())
    let max_base_bytes = (NAME_BYTES_LIMIT - DIR_SUFFIX.len())
        .min(FILE_NAME_BYTES_LIMIT.saturating_sub(extension.len()));
    if truncate_to_bytes(stem, max_base_bytes).is_empty() {
        return Err("文件扩展名过长，无法生成有效的短名称".into());
    }

    // 如果目标目录已存在，在基础名后加序号，并重新计算截断长度。
    let mut counter = 0;
    let (final_dir, final_base) = loop {
        let counter_suffix = if counter == 0 {
            String::new()
        } else {
            format!("-{}", counter)
        };
        let candidate_max = max_base_bytes.saturating_sub(counter_suffix.len());
        let candidate_stem = truncate_to_bytes(stem, candidate_max);
        if candidate_stem.is_empty() {
            return Err("无法生成不重复的短名称目录".into());
        }
        let candidate_base = format!("{}{}", candidate_stem, counter_suffix);
        let candidate_dir = parent_dir.join(format!("{}{}", candidate_base, DIR_SUFFIX));
        if !candidate_dir.exists() {
            break (candidate_dir, candidate_base);
        }
        counter += 1;
    };

    std::fs::create_dir(&final_dir).map_err(|e| format!("创建改名目录失败: {}", e))?;

    let new_name = format!("{}{}", final_base, extension);
    let moved_path = final_dir.join(&new_name);
    if let Err(e) = std::fs::rename(src_path, &moved_path) {
        let _ = std::fs::remove_dir(&final_dir);
        return Err(format!("移动并重命名文件失败: {}", e));
    }

    let stub_path = final_dir.join("原名.txt");
    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let stub_content = format!(
        "原始文件名: {}\n原始字节数: {} 字节\n改名原因: 超过 115Crypt 加密驱动文件名限制 383 字节\n新文件夹名: {}\n新文件名: {}\n改名时间: {}\n源路径: {}",
        original_name,
        original_bytes,
        final_dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        new_name,
        timestamp,
        file_path
    );
    let write_result = std::fs::File::create(&stub_path)
        .and_then(|mut file| file.write_all(stub_content.as_bytes()));
    if let Err(e) = write_result {
        let rollback_result = std::fs::rename(&moved_path, src_path);
        let _ = std::fs::remove_file(&stub_path);
        let _ = std::fs::remove_dir(&final_dir);
        return match rollback_result {
            Ok(_) => Err(format!("创建原名存根失败，已还原原文件: {}", e)),
            Err(rollback_error) => Err(format!(
                "创建原名存根失败且无法还原原文件: {}; 还原错误: {}",
                e, rollback_error
            )),
        };
    }

    let final_dir_name = final_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    log(&format!(
        "单文件改名包装完成: {} ({} 字节) -> {}/{}，已创建原名.txt",
        original_name, original_bytes, final_dir_name, new_name
    ));

    Ok(final_dir.to_string_lossy().to_string())
}

/// 从文件名提取 part 后缀（如 "xxx.part1.rar" → "part1.rar"）
fn extract_part_suffix(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    if let Some(pos) = lower.find(".part") {
        Some(name[pos..].to_string())
    } else {
        None
    }
}

/// 从 rar.exe 输出行解析百分比
/// rar 输出格式如 "Creating archive xxx.rar" 或 "Adding  file.mp4    45%"
fn parse_rar_progress(line: &str) -> Option<u8> {
    // 找末尾的 N% 模式
    let trimmed = line.trim();
    if let Some(pos) = trimmed.rfind('%') {
        // 往前找数字
        let before = &trimmed[..pos];
        let num_start = before.rfind(|c: char| !c.is_ascii_digit())?;
        let num_str = &before[num_start+1..];
        if let Ok(n) = num_str.parse::<u8>() {
            if n <= 100 {
                return Some(n);
            }
        }
    }
    None
}

/// GBK 解码字节数组为字符串（rar.exe 在中文 Windows 输出 GBK 编码）
fn decode_gbk(bytes: &[u8]) -> String {
    encoding_rs::GBK.decode(bytes).0.into_owned()
}

/// 将字节数组转为 hex 字符串，便于离线分析编码问题
fn hex_dump(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    // 限制长度，避免日志过大
    if s.len() > 4096 {
        format!("{}...(truncated, total={}B)", &s[..4096], bytes.len())
    } else {
        s
    }
}
