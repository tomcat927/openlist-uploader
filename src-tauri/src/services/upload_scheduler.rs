use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use crate::models::*;
use crate::services::alist_client::{AlistClient, AlistError};
use crate::services::queue_manager::{is_root_alist_path, QueueManager, FOUR_GB, FIVE_GB};
use crate::services::rate_limiter::RateLimiter;
use crate::utils::fs::MarkError;
use crate::utils::log::log;

/// 连续多少个任务因“网络/连接类”错误最终失败后，暂停队列并进入连通性探测
const NETWORK_FAIL_THRESHOLD: u32 = 3;
/// 熔断后每隔多少秒用一次真实写操作探测目标存储
const NETWORK_PROBE_INTERVAL_SECS: u64 = 120;
/// 连续探测成功多少次后判定恢复并自动继续
const NETWORK_PROBE_SUCCESS_REQUIRED: u32 = 2;

/// 判断错误是否属于网络/连接类（用于断网熔断，避免把额度、文件不存在、5GB 拦截等误判为断网）
fn is_network_error(error: &str) -> bool {
    let e = error.to_lowercase();
    const KEYS: [&str; 15] = [
        "eof",
        "forcibly closed",
        "connection reset",
        "connection refused",
        "connection aborted",
        "broken pipe",
        "timeout",
        "timed out",
        "dial tcp",
        "no such host",
        "tls handshake",
        "network is unreachable",
        "wsarecv",
        "wsasend",
        "i/o error",
    ];
    KEYS.iter().any(|k| e.contains(k))
}

/// 判断错误是否属于不可重试的配额/容量类（如 115「本月存储额度不足，升级VIP可继续上传」）。
/// 这类错误换任何文件都会失败，重试只会浪费时间与流量，应立即标记失败并停止整个队列。
fn is_quota_error(error: &str) -> bool {
    let e = error.to_lowercase();
    const KEYS: [&str; 11] = [
        "额度不足",
        "升级vip",
        "升级 vip",
        "存储额度",
        "空间不足",
        "容量不足",
        "quota",
        "insufficient storage",
        "storage limit",
        "no space left on device",
        "disk full",
    ];
    KEYS.iter().any(|k| e.contains(k))
}

/// 取 alist 路径的挂载根：/115Crypt/a/b -> /115Crypt
fn mount_root_of(alist_path: &str) -> Option<String> {
    let seg = alist_path
        .trim()
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    if seg.is_empty() {
        None
    } else {
        Some(format!("/{}", seg))
    }
}

pub struct UploadScheduler {
    queue_manager: Arc<QueueManager>,
}

impl UploadScheduler {
    pub fn new(queue_manager: Arc<QueueManager>) -> Self {
        Self { queue_manager }
    }

    pub async fn start_scheduler(&self) {
        self.start_scheduler_inner(None).await;
    }

    /// 主动只上传指定的单个队列任务（右键“只上传此文件”）。
    /// 复用完整的队列调度逻辑（重试、限速、通知），只是把“取任务”限定为该 task_id。
    pub async fn start_single_task(&self, task_id: String) {
        self.start_scheduler_inner(Some(task_id)).await;
    }

    async fn start_scheduler_inner(&self, only_task_id: Option<String>) {
        if self.queue_manager.is_uploading() {
            log("上传调度器已在运行中，跳过");
            return;
        }

        // 重置停止标志，确保新上传可以正常启动
       self.queue_manager.set_stop_after_current(false);
       self.queue_manager.reset_tasks_uploaded();

       // 取消上一轮可能遗留的定时关机
       if self.queue_manager.get_shutdown_deadline().await.is_some() {
           let _ = std::process::Command::new("shutdown").args(["/a"]).spawn();
           self.queue_manager.clear_shutdown_deadline().await;
           log("启动新上传任务，已取消上一轮遗留的定时关机");
       }

       let scheduler_start = chrono::Local::now();

       log("上传调度器启动");
        self.queue_manager.set_uploading(true);
        let config = self.queue_manager.config.read().await;
        let rate_limiter = Arc::new(RateLimiter::new(config.upload.speed_limit));
        let speed_limit_bytes = config.upload.speed_limit;
        let alist_base_url = config.alist.base_url.clone();
        let alist_token = config.alist.token.clone();
        let use_proxy = config.alist.use_system_proxy;
        let progress_notify_enabled = config.upload.progress_notify_enabled;
        let progress_notify_interval = config.upload.progress_notify_interval;
        let progress_notification = config.upload.notification.clone().filter(|n| n.enabled && !n.webhook_url.is_empty());
        drop(config);

        // 通过 AList admin API 设置服务端上传限速（控制 AList → 云盘速度）
        let alist_client_for_limit = AlistClient::new(alist_base_url, alist_token, use_proxy);
        let limit_set = if speed_limit_bytes > 0 {
            // bytes/s → KB/s
            let kb_per_sec = (speed_limit_bytes / 1024) as i64;
            match alist_client_for_limit.set_server_upload_limit(kb_per_sec).await {
                Ok(()) => {
                    log(&format!("已通过 AList API 设置服务端上传限速: {} KB/s", kb_per_sec));
                    true
                }
                Err(e) => {
                    log(&format!("设置 AList 服务端限速失败（限速将不生效）: {}", e));
                    false
                }
            }
        } else {
            false
        };

        let mut max_tasks_reached_logged = false;
        let mut network_tripped = false;

        // 上传进度通知定时器
        let progress_qm = self.queue_manager.clone_inner();
        let progress_notification_clone = progress_notification.clone();
        let progress_start = scheduler_start;
        let progress_handle = if progress_notify_enabled && progress_notification_clone.is_some() {
            let notification = progress_notification_clone.unwrap();
            Some(tokio::spawn(async move {
                let interval_secs = (progress_notify_interval * 60) as u64;
                loop {
                    tokio::time::sleep(Duration::from_secs(interval_secs)).await;
                    if !progress_qm.is_uploading() {
                        break;
                    }
                    let queue = progress_qm.queue.read().await;
                    let pending = queue.tasks.iter().filter(|t| t.status == TaskStatus::Pending).count();
                    let uploading = queue.tasks.iter().filter(|t| t.status == TaskStatus::Uploading).count();
                    let current_file = queue.tasks.iter()
                        .find(|t| t.status == TaskStatus::Uploading)
                        .map(|t| t.file.name.clone())
                        .unwrap_or_default();
                    let current_upload_size: u64 = queue.tasks.iter()
                        .find(|t| t.status == TaskStatus::Uploading)
                        .map(|t| t.file.size)
                        .unwrap_or(0);
                    drop(queue);

                    let succeeded = progress_qm.tasks_uploaded_in_run();
                    let failed_count = progress_qm.tasks_failed_in_run();
                    let remaining = (pending + uploading) as u32;
                    let processed = succeeded + failed_count;
                    let total = processed + remaining;
                    let progress_pct = if total > 0 {
                        (processed as f64 / total as f64 * 100.0).round() as u32
                    } else { 0 };

                    let uploaded_bytes: u64 = {
                        let history = progress_qm.history.read().await;
                        history.records.iter()
                            .take(succeeded as usize)
                            .filter(|t| t.status == TaskStatus::Completed)
                            .map(|t| t.file.size)
                            .sum()
                    };

                    let now = chrono::Local::now();
                    let elapsed = now - progress_start;
                    let elapsed_str = format_duration(elapsed);
                    let elapsed_secs = elapsed.num_seconds().max(1) as u64;
                    let avg_speed_bps = uploaded_bytes / elapsed_secs;
                    let now_str = now.format("%Y-%m-%d %H:%M:%S").to_string();

                    let mut msg = format!(
                        "📤 上传进度通知\n\
                         时间: {}\n\
                         进度: {}/{} ({}%)\n\
                         已上传: {} 个 ({})\n\
                         失败: {} 个\n\
                         剩余: {} 个\n\
                         已运行: {}\n\
                         平均速度: {}/s",
                        now_str,
                        processed, total, progress_pct,
                        succeeded, format_file_size(uploaded_bytes),
                        failed_count,
                        remaining,
                        elapsed_str,
                        format_file_size(avg_speed_bps)
                    );
                    if !current_file.is_empty() {
                        msg.push_str(&format!("\n当前上传: {} ({})", current_file, format_file_size(current_upload_size)));
                    } else {
                        msg.push_str("\n当前上传: 无");
                    }
                    UploadScheduler::send_text_notification(&notification, &msg).await;
                }
            }))
        } else {
            None
        };

        loop {
            if !self.queue_manager.is_uploading() {
                log("上传调度器收到停止信号，退出循环");
                break;
            }

            let config = self.queue_manager.config.read().await;

            // 断网熔断：连续多个任务因网络类错误失败，说明目标存储/出口不可达，继续重试没有意义
            if self.queue_manager.consecutive_network_failures() >= NETWORK_FAIL_THRESHOLD {
                let count = self.queue_manager.consecutive_network_failures();
                drop(config);
                log(&format!(
                    "连续 {} 个任务网络类失败，触发断网熔断：暂停队列，开始探测目标存储",
                    count
                ));
                {
                    let app_config = self.queue_manager.config.read().await;
                    if let Some(notification) = &app_config.upload.notification {
                        if notification.enabled && !notification.webhook_url.is_empty() {
                            let msg = format!(
                                "⚠️ 上传已自动暂停\n连续 {} 个任务因网络/连接错误失败（疑似目标网盘不可达）。\n将每 {} 秒用真实写操作探测一次，连续 {} 次成功后才自动继续。",
                                count, NETWORK_PROBE_INTERVAL_SECS, NETWORK_PROBE_SUCCESS_REQUIRED
                            );
                            Self::send_text_notification(notification, &msg).await;
                        }
                    }
                }
                self.queue_manager.reset_consecutive_network_failures();
                network_tripped = true;
                break;
            }

            if config.upload.max_tasks_per_run > 0
                && self.queue_manager.tasks_uploaded_in_run() >= config.upload.max_tasks_per_run
            {
                let limit = config.upload.max_tasks_per_run;
                drop(config);
                if self.get_active_task_count().await == 0 {
                    log(&format!("已达到本次上传任务数上限（{} 个），上传调度器自动结束", limit));
                    break;
                }
                if !max_tasks_reached_logged {
                    log(&format!("已达到本次上传任务数上限（{} 个），等待当前任务完成后结束", limit));
                    max_tasks_reached_logged = true;
                }
                sleep(Duration::from_millis(1000)).await;
                continue;
            }
            
            if !self.can_start_new_task(&config).await {
                drop(config);
                // 尽管停止标志已设置，也检查是否所有任务都已完成
                if self.get_active_task_count().await == 0 {
                    log("停止标志已设置且无活动任务，上传调度器结束");
                    break;
                }
                sleep(Duration::from_millis(1000)).await;
                continue;
            }

            let claimed_task = match only_task_id.as_deref() {
                Some(task_id) => self.queue_manager.claim_pending_task_by_id(task_id).await,
                None => self.queue_manager.claim_next_pending_task().await,
            };
            if let Some(task) = claimed_task {
                log(&format!("取到待上传任务: file={}, size={}B, alist_path={}", task.file.name, task.file.size, task.alist_path));
                let task_clone = task.clone();
                let queue_manager = Arc::clone(&self.queue_manager);
                self.queue_manager.processing_tasks.insert(task.id.clone(), task.clone());
                
                let rate_limiter_clone = Arc::clone(&rate_limiter);
                tokio::spawn(async move {
                    Self::execute_upload(queue_manager, task_clone, rate_limiter_clone).await;
                });

                if config.upload.concurrency == 1 {
                    drop(config);
                    while self.get_active_task_count().await > 0 {
                        sleep(Duration::from_millis(500)).await;
                    }
                }
            } else if self.get_active_task_count().await == 0 {
                if only_task_id.is_some() {
                    log("单文件上传任务已处理完（或已不在待上传列表），上传调度器结束");
                } else {
                    log("没有待上传任务且无活动任务，上传调度器自动结束");
                }
                break;
            } else {
                drop(config);
                sleep(Duration::from_millis(1000)).await;
            }
       }

       // 停止进度通知定时器
       if let Some(handle) = progress_handle {
           handle.abort();
       }

       // 恢复 AList 服务端上传限速为不限速
       if limit_set {
           if let Err(e) = alist_client_for_limit.set_server_upload_limit(-1).await {
               log(&format!("恢复 AList 服务端限速失败: {}", e));
           } else {
               log("已恢复 AList 服务端上传限速为不限速");
           }
       }

       self.queue_manager.set_uploading(false);

       // 队列自然完成或达到任务上限时发送飞书通知（手动停止或失败停止/断网熔断不发）
       if !network_tripped && !self.queue_manager.stop_after_current() {
           let config = self.queue_manager.config.read().await;
           if config.upload.notify_feishu_on_queue_complete
               && (self.queue_manager.tasks_uploaded_in_run() > 0
                   || self.queue_manager.tasks_failed_in_run() > 0)
           {
               if let Some(notification) = &config.upload.notification {
                   if notification.enabled && !notification.webhook_url.is_empty() {
                       let succeeded = self.queue_manager.tasks_uploaded_in_run();
                       let failed = self.queue_manager.tasks_failed_in_run();
                       let total = succeeded + failed;
                       let end_time = chrono::Local::now();
                       Self::send_queue_complete_notification(
                           notification,
                           total,
                           succeeded,
                           failed,
                           scheduler_start,
                           end_time,
                       )
                       .await;
                   }
              }
          }

           if config.upload.shutdown_after_complete
               && (self.queue_manager.tasks_uploaded_in_run() > 0
                   || self.queue_manager.tasks_failed_in_run() > 0)
           {
               let delay_minutes = config.upload.shutdown_delay_minutes;
               let delay_seconds = delay_minutes * 60;
               match std::process::Command::new("shutdown")
                   .args(["/s", "/t", &delay_seconds.to_string()])
                   .spawn()
               {
                   Ok(_) => {
                       let deadline = chrono::Utc::now()
                           + chrono::Duration::seconds(delay_seconds as i64);
                       self.queue_manager.set_shutdown_deadline(deadline).await;
                       log(&format!(
                           "已调度关机: delay={}分钟({}秒后)",
                           delay_minutes, delay_seconds
                       ));
                   }
                   Err(e) => {
                       log(&format!("调度关机失败: {}", e));
                   }
               }
           }
          drop(config);
       }

       self.queue_manager.set_uploading(false);

       if network_tripped {
           log("断网熔断：启动目标存储连通性探测任务");
           Self::spawn_network_recovery(self.queue_manager.clone_inner());
       }

       log("上传调度器已停止");
    }

    /// 熔断后等待目标存储恢复：用“真实写操作”（建临时目录再删除）经 OpenList 打到云端探测，
    /// 因为 OpenList 在本机/局域网内，单纯探本地服务无法反映到网盘的链路。
    async fn wait_for_network_recovery(queue_manager: Arc<QueueManager>) {
        let config = queue_manager.config.read().await;
        let base_url = config.alist.base_url.clone();
        let token = config.alist.token.clone();
        let use_proxy = config.alist.use_system_proxy;
        let notification = config
            .upload
            .notification
            .clone()
            .filter(|n| n.enabled && !n.webhook_url.is_empty());
        drop(config);

        let client = AlistClient::new(base_url, token, use_proxy);
        let mut success_streak: u32 = 0;

        loop {
            if queue_manager.is_uploading() {
                log("网络探测：检测到已有上传调度器在运行，退出探测");
                return;
            }

            // 从队列第一个待上传任务推断要探测的挂载根目录
            let mount_root = {
                let queue = queue_manager.queue.read().await;
                queue
                    .tasks
                    .iter()
                    .find(|t| t.status == TaskStatus::Pending)
                    .and_then(|t| mount_root_of(&t.alist_path))
            };
            let Some(mount_root) = mount_root else {
                log("网络探测：队列中没有待上传任务，退出探测");
                return;
            };

            sleep(Duration::from_secs(NETWORK_PROBE_INTERVAL_SECS)).await;

            if queue_manager.is_uploading() {
                log("网络探测：等待期间已有上传调度器启动，退出探测");
                return;
            }

            let reachable = Self::probe_storage_write(&client, &mount_root).await;
            if reachable {
                success_streak += 1;
                log(&format!(
                    "网络探测：目标存储暂时可达（{}/{}）",
                    success_streak, NETWORK_PROBE_SUCCESS_REQUIRED
                ));
            } else {
                if success_streak != 0 {
                    log("网络探测：目标存储又不可达，成功计数清零");
                }
                success_streak = 0;
            }

            if success_streak >= NETWORK_PROBE_SUCCESS_REQUIRED {
                log("网络探测：目标存储已恢复，自动继续上传队列");
                if let Some(n) = &notification {
                    Self::send_text_notification(
                        n,
                        "✅ 网络已恢复（目标存储可写），上传队列自动继续",
                    )
                    .await;
                }
                queue_manager.reset_consecutive_network_failures();
                Self::spawn_start_scheduler(queue_manager.clone_inner());
                return;
            }
        }
    }

    /// 真实写探测：在挂载根下建一个临时目录并删除，成功即说明 OpenList→云端链路可写。
    async fn probe_storage_write(client: &AlistClient, mount_root: &str) -> bool {
        let name = format!(".uploader_probe_{}", chrono::Utc::now().timestamp_millis());
        let dir = if mount_root == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", mount_root.trim_end_matches('/'), name)
        };
        match client.mkdir(&dir).await {
            Ok(()) => {
                if let Err(e) = client.remove_path(&dir).await {
                    log(&format!(
                        "网络探测：临时目录已创建但清理失败（可忽略）: path={}, error={}",
                        dir, e
                    ));
                }
                true
            }
            Err(e) => {
                log(&format!("网络探测：创建临时目录失败: path={}, error={}", dir, e));
                false
            }
        }
    }

    /// 用非 async 的辅助函数发起 spawn，避免 start_scheduler_inner / wait_for_network_recovery
    /// 之间因 async 递归导致 opaque type 循环（E0391）。
    fn spawn_network_recovery(queue_manager: Arc<QueueManager>) {
        tokio::spawn(async move {
            Self::wait_for_network_recovery(queue_manager).await;
        });
    }

    fn spawn_start_scheduler(queue_manager: Arc<QueueManager>) {
        tokio::spawn(async move {
            let scheduler = UploadScheduler::new(queue_manager);
            scheduler.start_scheduler().await;
        });
    }

    async fn can_start_new_task(&self, config: &AppConfig) -> bool {
        // 如果已设置停止标志，不再启动新任务
        if self.queue_manager.stop_after_current() {
            return false;
        }
        
        let active_count = self.get_active_task_count().await;
        active_count < config.upload.concurrency as usize
    }

    async fn get_active_task_count(&self) -> usize {
        self.queue_manager.processing_tasks.len()
    }

    async fn execute_upload(
        queue_manager: Arc<QueueManager>,
        mut task: UploadTask,
        rate_limiter: Arc<RateLimiter>,
    ) {
        log(&format!("开始上传: file={}, size={}B, alist_path={}, retry={}", task.file.name, task.file.size, task.alist_path, task.retry_count));
        if is_root_alist_path(&task.alist_path) {
            let error = "上传目标目录不能为根目录 /，请选择 Alist 中的具体目录".to_string();
            log(&format!("上传任务被拦截: task_id={}, file={}, alist_path=/, error={}", task.id, task.file.name, error));
            task.mark_failed(error);
            let _ = queue_manager.add_to_history(task.clone()).await;
            let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;
            queue_manager.processing_tasks.remove(&task.id);
            return;
        }

        // 115 网盘限制由 API 自身判断，不前端拦截（限制规则不明确，直接上传可能成功）
        
        // 入队时记录的文件大小可能已过期（如文件在入队后仍在下载/写入中持续增长），
        // 执行前以磁盘实际大小为准，保证 5GB 大文件保护等基于 size 的检查不被过期元数据绕过
        match tokio::fs::metadata(&task.file.path).await {
            Ok(meta) => {
                if meta.len() != task.file.size {
                    log(&format!("文件大小与入队时不一致，以磁盘实际大小为准: file={}, enqueue_size={}B, disk_size={}B", task.file.name, task.file.size, meta.len()));
                    task.file.size = meta.len();
                }
            }
            Err(e) => {
                log(&format!("获取文件实际大小失败，沿用入队时记录的大小: file={}, error={}", task.file.name, e));
            }
        }

        let config = queue_manager.config.read().await;
        let alist_config = config.alist.clone();
        let upload_config = config.upload.clone();
        drop(config);

        if upload_config.block_files_over_5gb && task.file.size > FIVE_GB {
            let error = format!("115 网盘非会员单个文件最大支持 5GB，{} 超过限制，已阻止上传。", task.file.name);
            log(&format!("上传任务被大文件保护拦截: task_id={}, file={}, size={}B, error={}", task.id, task.file.name, task.file.size, error));
            task.mark_failed(error);
            let _ = queue_manager.add_to_history(task.clone()).await;
            let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;
            queue_manager.processing_tasks.remove(&task.id);
            return;
        }

        if upload_config.warn_files_over_4gb && task.file.size > FOUR_GB {
            log(&format!("上传大文件风险提示: task_id={}, file={}, size={}B, message=超过4GB，可能因1小时内未完成导致Token过期", task.id, task.file.name, task.file.size));
        }
        
        let alist_client = AlistClient::new(
            alist_config.base_url.clone(),
            alist_config.token.clone(),
            alist_config.use_system_proxy,
        );

        log(&format!("调用 Alist API 上传: file_path={}, alist_path={}, as_task={}", task.file.path, task.alist_path, upload_config.as_task));
        let result = Self::upload_with_retry(
            &queue_manager,
            &mut task,
            &alist_client,
            &upload_config,
            rate_limiter,
        ).await;

        queue_manager.processing_tasks.remove(&task.id);

        match result {
            Ok(_) => {
                log(&format!("上传成功: file={}, size={}B, alist_path={}", task.file.name, task.file.size, task.alist_path));
                task.mark_completed();
                queue_manager.increment_tasks_uploaded();
                queue_manager.reset_consecutive_network_failures();
                let _ = queue_manager.add_to_history(task.clone()).await;
                let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;

                // 上传完成后按标记执行本地 delete- 改名（异步，不阻塞队列）
                if let Some(mark) = task.upload_mark.clone() {
                    spawn_mark_uploaded(Arc::clone(&queue_manager), mark, task.file.path.clone());
                }

                // 上传成功后刷新目标目录，触发 OpenList 增量索引更新
                if upload_config.refresh_index_after_upload {
                    let refresh_client = AlistClient::new(
                        alist_config.base_url.clone(),
                        alist_config.token.clone(),
                        alist_config.use_system_proxy,
                    );
                    if let Err(e) = refresh_client.refresh_directory(&task.alist_path).await {
                        log(&format!("刷新目标目录失败（不影响上传结果）: path={}, error={}", task.alist_path, e));
                    }
                }
            }
            Err((e, api_response)) => {
                log(&format!("上传出错: file={}, error={}, retry_count={}", task.file.name, e, task.retry_count));
                // 保存 API 原始返回值，供前端排查
                if let Some(ref raw) = api_response {
                    task.api_response = Some(raw.clone());
                }
                let config = queue_manager.config.read().await;
                let max_retries = config.upload.max_retries;

                // 不可重试错误（配额/容量类）：不重试，立即标记失败并停止整个队列，
                // 避免每个文件都重试满 max_retries 次后继续拿下一个文件空转
                if is_quota_error(&e) {
                    log(&format!("检测到不可重试错误（配额/容量不足类），跳过重试并停止整个上传队列: file={}, error={}", task.file.name, e));
                    let notification = config.upload.notification.clone()
                        .filter(|n| n.enabled && !n.webhook_url.is_empty());
                    drop(config);
                    task.mark_failed(e.clone());
                    queue_manager.increment_tasks_failed();
                    queue_manager.reset_consecutive_network_failures();
                    let _ = queue_manager.add_to_history(task.clone()).await;
                    let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;
                    let _ = queue_manager.mark_queue_failed(task.file.name.clone(), e.clone()).await;
                    if let Some(notification) = &notification {
                        let msg = format!(
                            "上传失败通知\n文件: {}\n错误: {}\n状态: 配额/容量不足等不可重试错误，队列已停止；请先处理账号额度或空间后再手动开始上传",
                            task.file.name, e
                        );
                        Self::send_text_notification(notification, &msg).await;
                    }
                    queue_manager.set_uploading(false);
                    queue_manager.set_stop_after_current(true);
                    return;
                }

                if task.retry_count >= max_retries {
                   log(&format!("达到最大重试次数({})，标记为失败: file={}", max_retries, task.file.name));
                   task.mark_failed(e.clone());
                   queue_manager.increment_tasks_failed();
                   // 断网熔断计数：网络/连接类失败累加，其它失败清零
                   if is_network_error(&e) {
                       queue_manager.increment_consecutive_network_failures();
                   } else {
                       queue_manager.reset_consecutive_network_failures();
                   }
                   let _ = queue_manager.add_to_history(task.clone()).await;
                    let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;
                    
                    let _ = queue_manager.mark_queue_failed(task.file.name.clone(), e.clone()).await;
                    
                    // 发送通知
                    let app_config = queue_manager.config.read().await;
                    if let Some(notification) = &app_config.upload.notification {
                        if notification.enabled && !notification.webhook_url.is_empty() {
                            Self::send_failure_notification(
                                &task.file.name,
                                &e,
                                notification,
                            ).await;
                        }
                    }
                    drop(app_config);
                    
                    // 根据 fail_action 决定是否停止整个队列
                    let fail_action = config.upload.fail_action.clone();
                    drop(config);
                    if fail_action == "skip" {
                        log(&format!("fail_action=skip，跳过失败文件继续上传: file={}", task.file.name));
                    } else {
                        // 停止整个队列
                        log(&format!("停止整个上传队列: 文件上传失败: file={}", task.file.name));
                        queue_manager.set_uploading(false);
                        queue_manager.set_stop_after_current(true);
                    }
                } else {
                    drop(config);

                    // 调度器已停止（用户点停止/到点结束）时不再重试，直接标记失败入历史，
                    // 避免任务以 Pending/100% 状态永远卡在队列里
                    if !queue_manager.is_uploading() {
                        log(&format!("调度器已停止，任务不再重试，标记为失败入历史: file={}", task.file.name));
                        let last_error = format!("{}（调度器停止时中止重试）", e);
                        task.mark_failed(last_error);
                        queue_manager.increment_tasks_failed();
                        let _ = queue_manager.add_to_history(task.clone()).await;
                        let _ = queue_manager.remove_completed_from_queue(task.id.clone()).await;
                        return;
                    }

                    // 阶梯等待：检测到 IO 错误（USB 闪断等）时阶梯延迟重试，总约 10 分钟
                        let is_io_error = e.contains("os error") || e.contains("IO 错误") || e.contains("系统找不到");
                        if is_io_error {
                            let delay_secs = match task.retry_count {
                                0 => 30,
                                1 => 60,
                                2 => 120,
                                3 => 150,
                                _ => 240,
                            };
                            log(&format!("检测到 IO 错误，阶梯等待 {}s 后重试: file={}, retry={}/{}", delay_secs, task.file.name, task.retry_count + 1, max_retries));
                            sleep(Duration::from_secs(delay_secs)).await;
                        }
                    log(&format!("上传失败，准备重试: file={}, retry={}/{}", task.file.name, task.retry_count + 1, max_retries));
                    task.increment_retry();
                    let _ = queue_manager.update_task(task.id.clone(), task).await;
                }
            }
        }
    }

    async fn upload_with_retry(
        queue_manager: &Arc<QueueManager>,
        task: &mut UploadTask,
        alist_client: &AlistClient,
        config: &UploadConfig,
        rate_limiter: Arc<RateLimiter>,
    ) -> Result<(), (String, Option<String>)> {
        match alist_client.upload_file(
            &task.file.path,
            &task.alist_path,
            config.as_task,
            &config.upload_method,
            Some(rate_limiter),
            config.file_exists_strategy.value == "overwrite",
        ).await {
            Ok(Some(alist_task_id)) => {
                log(&format!("等待 Alist 后台上传任务完成: file={}, alist_task_id={}", task.file.name, alist_task_id));
                Self::wait_for_alist_task(queue_manager, task, alist_client, &alist_task_id).await
                    .map_err(|e| (e, None))
            }
            Ok(None) => Ok(()),
            Err(AlistError::FileExists) => {
                // Overwrite: false + 云端已存在同名文件：视为已上传完成，不重传
                log(&format!("云端已存在同名文件，直接标记完成: file={}, alist_path={}", task.file.name, task.alist_path));
                Ok(())
            }
            Err(AlistError::ApiWithResponse { message, raw }) => {
                log(&format!("Alist API 上传失败: file={}, error={}, raw={}", task.file.name, message, raw));
                Err((message, Some(raw)))
            }
            Err(e) => {
                log(&format!("Alist API 上传失败: file={}, error={}", task.file.name, e));
                Err((e.to_string(), None))
            }
        }
    }

    async fn wait_for_alist_task(
        queue_manager: &Arc<QueueManager>,
        task: &mut UploadTask,
        alist_client: &AlistClient,
        alist_task_id: &str,
    ) -> Result<(), String> {
        let mut missing_checks = 0;

        loop {
            sleep(Duration::from_secs(2)).await;

            let tasks = alist_client.get_upload_tasks().await.map_err(|e| {
                log(&format!("查询 Alist 后台上传任务失败: file={}, alist_task_id={}, error={}", task.file.name, alist_task_id, e));
                e.to_string()
            })?;

            let Some(alist_task) = tasks.into_iter().find(|item| item.id == alist_task_id) else {
                let exists = alist_client.check_file_exists(&task.alist_path, &task.file.name).await.map_err(|e| {
                    log(&format!("确认 Alist 后台上传结果失败: file={}, alist_task_id={}, error={}", task.file.name, alist_task_id, e));
                    e.to_string()
                })?;

                if exists {
                    log(&format!("Alist 后台上传任务已从未完成列表消失且目标文件存在: file={}, alist_task_id={}", task.file.name, alist_task_id));
                    task.progress = 100.0;
                    task.speed = 0;
                    let _ = queue_manager.update_task(task.id.clone(), task.clone()).await;
                    return Ok(());
                }

                missing_checks += 1;
                // 任务从 undone 消失后，目标目录可能因 OpenList 缓存（cache_expiration）暂查不到文件，
                // 用 refresh=true 的目录列表查询可穿透缓存，但仍需留出驱动落盘时间。
                // 等待窗口：15 次 x 2s = 30 秒，覆盖慢速落盘场景
                if missing_checks < 15 {
                    log(&format!("Alist 后台上传任务已从未完成列表消失，等待目标文件出现在目录中: file={}, alist_task_id={}, check={}/15", task.file.name, alist_task_id, missing_checks));
                    continue;
                }

                // 任务消失且文件不存在：查已完成任务列表找失败错误信息
                let mut error_detail = format!("Alist 后台上传任务已消失，但目标目录中未找到文件 {}", task.file.name);
                let mut found_error = false;
                match alist_client.get_all_upload_tasks().await {
                    Ok(done_tasks) => {
                        if let Some(failed_task) = done_tasks.into_iter().find(|t| t.id == alist_task_id) {
                            if !failed_task.error.is_empty() {
                                error_detail = format!("OpenList 后台任务失败: {}", failed_task.error);
                                task.api_response = Some(format!("{{\"state\":{},\"error\":\"{}\",\"status\":\"{}\"}}", failed_task.state, failed_task.error, failed_task.status));
                                log(&format!("查到失败任务错误: file={}, alist_task_id={}, error={}", task.file.name, alist_task_id, failed_task.error));
                                found_error = true;
                            }
                        }
                    }
                    Err(e) => {
                        log(&format!("查询已完成任务列表失败，无法获取错误详情: {}", e));
                    }
                }
                if !found_error {
                    // 没拿到后台错误原文时，把排查结论记进 api_response，便于前端与日志对照
                    task.api_response = Some(format!(
                        "{{\"task_id\":\"{}\",\"query\":\"/api/task/upload/done\",\"result\":\"任务不在已完成列表或 error 为空\"}}",
                        alist_task_id
                    ));
                    // 大文件场景给出可操作提示：115 对大文件/高频转存可能静默拒绝（如 upload reach the limit）
                    if task.file.size > FOUR_GB {
                        error_detail.push_str("。文件较大（>4GB），可能是 115 对大文件转存的限制（非会员单文件上限 5GB），建议开启大文件保护并用分卷压缩后重传；实际错误可在 OpenList 网页后台的任务页查看");
                    }
                }

                log(&format!("Alist 后台上传结果确认失败: file={}, alist_task_id={}, error={}", task.file.name, alist_task_id, error_detail));
                return Err(error_detail);
            };

            missing_checks = 0;

            let progress_f = alist_task.progress.clamp(0.0, 100.0);
            // 保留一位小数并向下取整；未完成前最高 99.9，避免 99.95 被截成 99 卡在“上传中 99%”
            let mut progress = (progress_f * 10.0).floor() / 10.0;
            if alist_task.state != 2 {
                progress = progress.min(99.9);
            }
            let now = chrono::Utc::now();

            // 速度计算：仅当进度推进时，用 (Δprogress × size / 100) / Δt 估算字节/秒
            // 进度未变则保留上次速度（与 OpenList 前端一致）；首次记录基线，不产出速度
            if task.prev_ts.is_none() {
                task.prev_progress = progress_f;
                task.prev_ts = Some(now);
            } else if (progress_f - task.prev_progress).abs() > f64::EPSILON {
                let prev_ts = task.prev_ts.unwrap();
                let dt = (now - prev_ts).num_milliseconds();
                if dt > 0 {
                    let delta_bytes = ((progress_f - task.prev_progress).abs() / 100.0) * task.file.size as f64;
                    let speed = (delta_bytes / dt as f64 * 1000.0) as u64;
                    task.speed = speed;
                }
                task.prev_progress = progress_f;
                task.prev_ts = Some(now);
            }

            if task.progress != progress || task.speed > 0 {
                task.progress = progress;
                let _ = queue_manager.update_task(task.id.clone(), task.clone()).await;
            }

            log(&format!(
                "Alist 后台上传任务状态: file={}, alist_task_id={}, state={}, status={}, progress={}%, error={}",
                task.file.name,
                alist_task_id,
                alist_task.state,
                alist_task.status,
                alist_task.progress,
                alist_task.error
            ));

            if alist_task.state == 2 {
                log(&format!("Alist 后台上传任务完成: file={}, alist_task_id={}", task.file.name, alist_task_id));
                task.progress = 100.0;
                task.speed = 0;
                let _ = queue_manager.update_task(task.id.clone(), task.clone()).await;
                return Ok(());
            }

            if alist_task.state == 3 || alist_task.state == 4 || !alist_task.error.is_empty() {
                let error = if alist_task.error.is_empty() {
                    format!("Alist 后台上传任务失败: state={}, status={}", alist_task.state, alist_task.status)
                } else {
                    alist_task.error
                };
                log(&format!("Alist 后台上传任务失败: file={}, alist_task_id={}, error={}", task.file.name, alist_task_id, error));
                return Err(error);
            }
        }
    }

    async fn send_failure_notification(
        file_name: &str,
        error: &str,
        notification: &NotificationConfig,
    ) {
        let message = format!(
            "上传失败通知\n文件: {}\n错误: {}\n状态: 队列已停止，等待人工处理\n请检查文件路径、OpenList 服务状态或网络连接",
            file_name, error
        );
        Self::send_text_notification(notification, &message).await;
    }

    pub async fn test_notification(notification: &NotificationConfig) -> Result<(), String> {
        let message = "## 测试通知\n\n\
            **内容**: 这是一条来自 Alist Uploader 的测试通知\n\
            **状态**: 通知配置有效\n\n\
            _如果你看到这条消息，说明 Webhook 配置正确_";

        let payload = serde_json::json!({
            "msg_type": "interactive",
            "card": {
                "header": {
                    "title": {
                        "tag": "plain_text",
                        "content": "Alist Uploader 测试通知"
                    },
                    "template": "green"
                },
                "elements": [{
                    "tag": "div",
                    "text": {
                        "tag": "lark_md",
                        "content": message
                    }
                }]
            }
        });

        for channel in &notification.channels {
            match channel.as_str() {
                "feishu" => {
                    Self::post_feishu_card(&notification.webhook_url, &payload)
                        .await
                        .map_err(|e| format!("发送飞书测试通知失败: {}", e))?;
                }
                _ => {
                    log::warn!("不支持的通知渠道: {}", channel);
                }
            }
        }

        log::info!("测试通知发送成功");
        Ok(())
    }
   async fn send_queue_complete_notification(
       notification: &NotificationConfig,
       total: u32,
       succeeded: u32,
       failed: u32,
       start_time: chrono::DateTime<chrono::Local>,
       end_time: chrono::DateTime<chrono::Local>,
   ) {
       let duration = end_time - start_time;
       let duration_str = format_duration(duration);
       let start_str = start_time.format("%Y-%m-%d %H:%M:%S").to_string();
       let end_str = end_time.format("%Y-%m-%d %H:%M:%S").to_string();

       let (title, template) = if failed > 0 {
           ("上传队列完成（含失败）", "orange")
       } else {
           ("上传队列完成", "green")
       };

       let message = format!(
           "## 上传队列已完成\n\n\
            **开始时间**: {}\n\
            **结束时间**: {}\n\
            **耗时**: {}\n\
            **总任务数**: {}\n\
            **成功**: {}\n\
            **失败**: {}",
           start_str, end_str, duration_str, total, succeeded, failed
       );

       let payload = serde_json::json!({
           "msg_type": "interactive",
           "card": {
               "header": {
                   "title": {
                       "tag": "plain_text",
                       "content": title
                   },
                   "template": template
               },
               "elements": [{
                   "tag": "div",
                   "text": {
                       "tag": "lark_md",
                       "content": message
                   }
               }]
           }
       });

       for channel in &notification.channels {
           match channel.as_str() {
               "feishu" => {
                   if let Err(e) = Self::post_feishu_card(&notification.webhook_url, &payload).await {
                       log::error!("发送队列完成通知失败: {}", e);
                   } else {
                       log::info!("队列完成通知发送成功: total={}, succeeded={}, failed={}", total, succeeded, failed);
                   }
               }
               _ => {
                   log::warn!("不支持的通知渠道: {}", channel);
               }
           }
       }
   }

    pub async fn send_schedule_notification(
        notification: &NotificationConfig,
        event_type: &str,
        start_time: &str,
        end_time: &str,
        stats: ScheduleStats,
    ) {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let msg = match event_type {
            "start" => {
                let mut msg = format!(
                    "📤 定时上传开始\n\
                     时间: {}\n\
                     定时时段: {} ~ {}\n\
                     队列待上传: {} 个 ({}",
                    now, start_time, end_time, stats.pending_count,
                    format_file_size(stats.pending_bytes)
                );
                msg.push(')');
                msg
            }
            "stop" => {
                let mut msg = format!(
                    "⏹️ 定时上传结束\n\
                     时间: {}\n\
                     定时时段: {} ~ {}\n\
                     本轮已上传: {} 个 ({})\n\
                     本轮失败: {} 个",
                    now, start_time, end_time,
                    stats.uploaded_count, format_file_size(stats.uploaded_bytes),
                    stats.failed_count
                );
                if stats.uploading_count > 0 {
                    msg.push_str(&format!("\n当前仍在上传: {} 个任务，等待完成后停止", stats.uploading_count));
                } else {
                    msg.push_str("\n无正在上传的任务，已全部停止");
                }
                if stats.pending_count > 0 {
                    msg.push_str(&format!("\n剩余未上传: {} 个", stats.pending_count));
                }
                msg
            }
            _ => return,
        };

        UploadScheduler::send_text_notification(notification, &msg).await;
    }

    async fn post_feishu_card(webhook_url: &str, payload: &serde_json::Value) -> Result<(), reqwest::Error> {
        reqwest::Client::new()
            .post(webhook_url)
            .header("Content-Type", "application/json")
            .json(payload)
            .send()
            .await
            .map(|_| ())
    }

    /// 发送纯文本飞书通知
    pub async fn send_text_notification(notification: &NotificationConfig, text: &str) {
        for channel in &notification.channels {
            match channel.as_str() {
                "feishu" => {
                    let payload = serde_json::json!({
                        "msg_type": "text",
                        "content": { "text": text }
                    });
                    if let Err(e) = Self::post_feishu_card(&notification.webhook_url, &payload).await {
                        log::error!("发送飞书文本通知失败: {}", e);
                    } else {
                        log::info!("飞书文本通知发送成功");
                    }
                }
                _ => {
                    log::warn!("不支持的通知渠道: {}", channel);
                }
            }
        }
    }

   pub fn stop_scheduler(&self) {
       self.queue_manager.set_uploading(false);
   }
}

fn format_duration(duration: chrono::Duration) -> String {
    let total_secs = duration.num_seconds();
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    if hours > 0 {
        format!("{}小时{}分钟{}秒", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("{}分钟{}秒", minutes, seconds)
    } else {
        format!("{}秒", seconds)
    }
}

fn format_file_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut idx = 0;
    while size >= 1024.0 && idx < units.len() - 1 {
        size /= 1024.0;
        idx += 1;
    }
    format!("{:.2} {}", size, units[idx])
}

pub struct ScheduleStats {
    pub pending_count: usize,
    pub pending_bytes: u64,
    pub uploaded_count: u32,
    pub uploaded_bytes: u64,
    pub failed_count: u32,
    pub uploading_count: usize,
}

/// 上传完成后异步执行：批次完成判定 → 写入待清理记录 →（按开关）加 delete- 前缀。
/// rename 开关关闭时只写待清理记录；改名被占用（资源管理器/杀毒软件等）时延迟重试两次（5s/20s），
/// 仍失败可稍后在待清理列表中手动标记。
pub fn spawn_mark_uploaded(queue_manager: Arc<QueueManager>, mark: UploadMark, file_path: String) {
    tokio::spawn(async move {
        let target_path = match &mark {
            UploadMark::File => file_path.clone(),
            UploadMark::Folder { path } => path.clone(),
        };

        // 1. 完成判定：批次未全部成功时跳过（最后一个任务完成时会再次触发）
        let summary = match queue_manager.check_upload_complete(&file_path, &mark).await {
            Ok(summary) => summary,
            Err(MarkError::Skip(reason)) => {
                log(&format!("delete- 标记跳过: {}，原因: {}", target_path, reason));
                return;
            }
            Err(MarkError::Io(reason)) => {
                log(&format!("delete- 标记检查异常: {}，原因: {}", target_path, reason));
                return;
            }
        };

        // 2. 批次已完成：写入/刷新待清理记录（与 rename 开关无关）
        queue_manager.upsert_cleanup_record(&target_path, &mark, &summary).await;

        // 3. rename 开关关闭则只记录、不加前缀
        if !queue_manager.mark_uploaded_enabled().await {
            return;
        }

        // 4. 加 delete- 前缀：瞬时占用延迟重试两次（5s/20s）
        let retry_delays = [5u64, 20u64];
        let mut attempt = 0usize;
        loop {
            match queue_manager.mark_uploaded(&target_path).await {
                Ok(new_path) => {
                    queue_manager
                        .update_cleanup_record_marked(&target_path, new_path.clone())
                        .await;
                    if new_path == target_path {
                        log(&format!("已带 delete- 前缀，无需重复标记: {}", target_path));
                    } else {
                        log(&format!("已标记上传完成(可删除): {} -> {}", target_path, new_path));
                    }
                    return;
                }
                Err(MarkError::Skip(reason)) => {
                    log(&format!("delete- 标记跳过（可在待清理列表查看）: {}，原因: {}", target_path, reason));
                    return;
                }
                Err(MarkError::Io(reason)) => {
                    if attempt >= retry_delays.len() {
                        log(&format!(
                            "delete- 标记失败，已放弃重试（可稍后在待清理列表中手动标记）: {}，原因: {}",
                            target_path, reason
                        ));
                        return;
                    }
                    log(&format!(
                        "delete- 标记失败，{} 秒后重试({}/{}): {}，原因: {}",
                        retry_delays[attempt],
                        attempt + 1,
                        retry_delays.len(),
                        target_path,
                        reason
                    ));
                    sleep(Duration::from_secs(retry_delays[attempt])).await;
                    attempt += 1;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_errors_are_non_retryable() {
        assert!(is_quota_error(
            "OpenList 后台任务失败: 本月存储额度不足，升级VIP可继续上传: unexpected error"
        ));
        assert!(is_quota_error("quota exceeded"));
        assert!(is_quota_error("Insufficient Storage"));
        assert!(!is_quota_error("connection reset by peer"));
        assert!(!is_quota_error("failed to make dir"));
    }
}

