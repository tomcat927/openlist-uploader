use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Uploading,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
}

/// 上传完成后的本地 delete- 改名标记方式
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UploadMark {
    /// 拖入的是文件夹：该文件夹产生的全部任务完成后，把本地文件夹改名为 delete- 前缀
    Folder { path: String },
    /// 拖入的是单个文件：本任务完成后把该文件改名为 delete- 前缀
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadTask {
    pub id: String,
    pub file: FileInfo,
    pub alist_path: String,
    pub status: TaskStatus,
    pub progress: f64,
    pub retry_count: u32,
    pub error: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub duration: Option<u64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// 上传速度（字节/秒），仅 status=uploading 时有效，前端用于显示
    #[serde(default)]
    pub speed: u64,
    /// 用户已手动处理（如已通过网页等其他方式补传成功），仅失败记录展示用
    #[serde(default)]
    pub resolved: bool,
    /// 上传失败时 OpenList API 的完整返回值（原始 JSON body），用于排查问题
    #[serde(default)]
    pub api_response: Option<String>,
    /// 上一次轮询的进度百分比（0.0-100.0），仅内存使用，不持久化
    #[serde(skip)]
    pub prev_progress: f64,
    /// 上一次轮询的时间戳（仅内存使用，不持久化）
    #[serde(skip)]
    pub prev_ts: Option<DateTime<Utc>>,
    /// 上传完成后本地 delete- 改名标记（旧记录无该字段时为 None，不参与标记）
    #[serde(default)]
    pub upload_mark: Option<UploadMark>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddToQueueResult {
    pub tasks: Vec<UploadTask>,
    pub warnings: Vec<String>,
}

impl UploadTask {
    pub fn new(file_path: String, alist_path: String) -> Self {
        let file_name = file_path
            .split('/')
            .last()
            .or_else(|| file_path.split('\\').last())
            .unwrap_or("unknown")
            .to_string();

        Self {
            id: Uuid::new_v4().to_string(),
            file: FileInfo {
                path: file_path,
                name: file_name,
                size: 0,
                relative_path: None,
            },
            alist_path,
            status: TaskStatus::Pending,
            progress: 0.0,
            retry_count: 0,
            error: None,
            start_time: None,
            end_time: None,
            duration: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            speed: 0,
            resolved: false,
            api_response: None,
            prev_progress: 0.0,
            prev_ts: None,
            upload_mark: None,
        }
    }

    pub fn update_status(&mut self, status: TaskStatus) {
        self.status = status;
        self.updated_at = Utc::now();
    }

    pub fn mark_uploading(&mut self) {
        self.status = TaskStatus::Uploading;
        self.start_time = Some(Utc::now());
        self.updated_at = Utc::now();
        self.error = None;
        self.speed = 0;
        self.prev_progress = 0.0;
        self.prev_ts = None;
    }

    pub fn mark_completed(&mut self) {
        self.status = TaskStatus::Completed;
        self.end_time = Some(Utc::now());
        self.progress = 100.0;
        self.updated_at = Utc::now();
        self.speed = 0;
        if let Some(start) = self.start_time {
            self.duration = Some((Utc::now() - start).num_seconds() as u64);
        }
    }

    pub fn mark_failed(&mut self, error: String) {
        self.status = TaskStatus::Failed;
        self.end_time = Some(Utc::now());
        self.error = Some(error);
        self.updated_at = Utc::now();
        self.speed = 0;
        if let Some(start) = self.start_time {
            self.duration = Some((Utc::now() - start).num_seconds() as u64);
        }
    }

    pub fn increment_retry(&mut self) {
        self.retry_count += 1;
        self.status = TaskStatus::Pending;
        self.updated_at = Utc::now();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlistConfig {
    pub base_url: String,
    pub token: String,
    pub username: String,
    pub password: String,
    #[serde(default = "default_auto_login")]
    pub auto_login: bool,
    /// Alist 可执行文件路径，填写后启动本软件时自动启动 Alist
    #[serde(default)]
    pub exe_path: String,
    /// 退出本软件时同时关闭 Alist 进程
    #[serde(default = "default_true")]
    pub kill_on_exit: bool,
    /// 后台启动 Alist（隐藏控制台窗口），默认开启
    #[serde(default = "default_true")]
    pub run_in_background: bool,
    /// 是否使用系统代理（默认关闭，本地通信通常不需要代理）
    #[serde(default)]
    pub use_system_proxy: bool,
}

impl Default for AlistConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:5244".to_string(),
            token: String::new(),
            username: String::new(),
            password: String::new(),
            auto_login: true,
            exe_path: String::new(),
            kill_on_exit: true,
            run_in_background: true,
            use_system_proxy: false,
        }
    }
}

fn default_auto_login() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileExistsStrategy {
    #[serde(rename = "strategy")]
    pub value: String, // "ask", "overwrite", "skip", "rename"
}

impl Default for FileExistsStrategy {
    fn default() -> Self {
        Self {
            value: "ask".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledUpload {
    pub enabled: bool,
    pub start_time: String, // "HH:MM" format
    pub end_time: String,   // "HH:MM" format
    #[serde(default)]
    pub notify_on_start: bool,
    #[serde(default)]
    pub notify_on_stop: bool,
}

impl Default for ScheduledUpload {
    fn default() -> Self {
        Self {
            enabled: false,
            start_time: "03:00".to_string(),
            end_time: "07:00".to_string(),
            notify_on_start: false,
            notify_on_stop: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadConfig {
    pub concurrency: u8,
    pub max_retries: u32,
    /// 上传限速（字节/秒），0 表示不限速
    #[serde(default)]
    pub speed_limit: u64,
    pub as_task: bool,
    #[serde(default = "default_upload_method")]
    pub upload_method: String,
    #[serde(default = "default_alist_path")]
    pub last_alist_path: String,
    #[serde(default = "default_true")]
    pub block_files_over_5gb: bool,
    #[serde(default = "default_true")]
    pub warn_files_over_4gb: bool,
    pub file_exists_strategy: FileExistsStrategy,
    /// 上传失败后行为："stop"（停止队列，默认）或 "skip"（跳过继续）
    #[serde(default = "default_fail_action")]
    pub fail_action: String,
    pub show_progress: bool,
    /// 拦截同一文件重复添加到不同目标路径（默认开启）
    #[serde(default = "default_true")]
    pub block_duplicate_file_upload: bool,
    /// 分卷压缩成功后删除原文件（默认开启）
    #[serde(default = "default_true")]
    pub delete_source_after_compress: bool,
   #[serde(default)]
   pub notify_on_complete: bool,
   #[serde(default)]
   pub notify_feishu_on_queue_complete: bool,
   #[serde(default)]
   pub shutdown_after_complete: bool,
   #[serde(default = "default_shutdown_delay_minutes")]
   pub shutdown_delay_minutes: u32,
   #[serde(default)]
   pub minimize_on_close: bool,
    /// 每轮上传任务数上限，0 表示不限
    #[serde(default)]
    pub max_tasks_per_run: u32,
    /// 启动时自动检查更新（默认开启）
    #[serde(default = "default_true")]
    pub check_update_on_startup: bool,
    /// 开机自启动（默认关闭）
    #[serde(default)]
    pub auto_start_on_boot: bool,
    /// 静默启动：启动时不显示主窗口，仅后台运行（默认关闭）
    #[serde(default)]
    pub start_silent: bool,
    /// 上传期间定时发送进度通知（默认关闭）
    #[serde(default)]
    pub progress_notify_enabled: bool,
    /// 进度通知间隔（分钟，默认 30）
    #[serde(default = "default_progress_notify_interval")]
    pub progress_notify_interval: u32,
    /// 上传成功后刷新目标目录触发 OpenList 增量索引（默认开启）
    #[serde(default = "default_true")]
    pub refresh_index_after_upload: bool,
    /// 上传完成后本地文件/文件夹加 delete- 前缀标记可删除（默认开启）
    #[serde(default = "default_true")]
    pub mark_uploaded_delete_prefix: bool,
    /// WinRAR (rar.exe) 路径，用于大文件分卷压缩
    #[serde(default = "default_rar_path")]
    pub rar_path: String,
    /// 分卷压缩每卷大小（MB，默认 2000）
    #[serde(default = "default_volume_mb")]
    pub split_volume_mb: u64,
    pub schedule: Option<ScheduledUpload>,
    pub notification: Option<NotificationConfig>,
}

fn default_progress_notify_interval() -> u32 {
    30
}

fn default_rar_path() -> String {
    "C:\\Program Files\\WinRAR\\rar.exe".to_string()
}

fn default_volume_mb() -> u64 {
    2000
}

fn default_upload_method() -> String {
    "stream".to_string()
}

fn default_shutdown_delay_minutes() -> u32 {
    10
}

fn default_alist_path() -> String {
    "/".to_string()
}

fn default_true() -> bool {
    true
}

fn default_fail_action() -> String {
    "stop".to_string()
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            concurrency: 1,
            max_retries: 5,
            speed_limit: 0,
            as_task: true,
            upload_method: "stream".to_string(),
            last_alist_path: "/".to_string(),
            block_files_over_5gb: true,
            warn_files_over_4gb: true,
            file_exists_strategy: FileExistsStrategy::default(),
            fail_action: "stop".to_string(),
            show_progress: false,
            block_duplicate_file_upload: true,
            delete_source_after_compress: true,
           notify_on_complete: false,
           notify_feishu_on_queue_complete: false,
           shutdown_after_complete: false,
           shutdown_delay_minutes: 10,
           minimize_on_close: true,
            max_tasks_per_run: 0,
            check_update_on_startup: true,
            auto_start_on_boot: false,
            start_silent: false,
            progress_notify_enabled: false,
            progress_notify_interval: 30,
            refresh_index_after_upload: true,
            mark_uploaded_delete_prefix: true,
            rar_path: default_rar_path(),
            split_volume_mb: default_volume_mb(),
            schedule: Some(ScheduledUpload::default()),
            notification: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub webhook_url: String,
    pub channels: Vec<String>, // "feishu", "dingtalk", etc.
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            webhook_url: String::new(),
            channels: vec!["feishu".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockedReason {
    NameTooLong {
        segment: String,
        actual_bytes: usize,
        limit_bytes: usize,
    },
    TargetPathTooLong {
        segment: String,
        actual_bytes: usize,
        limit_bytes: usize,
    },
    FileTooLarge {
        actual_bytes: u64,
        limit_bytes: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedFileRecord {
    pub file_path: String,
    pub file_name: String,
    pub file_size: u64,
    pub reason: String,
    /// 结构化拦截原因，用于前端决定可执行的处理方式。
    /// 旧记录没有该字段时由 serde 默认为空，继续使用 reason 兼容显示。
    #[serde(default)]
    pub reasons: Vec<BlockedReason>,
    /// 被拦截路径在记录时是否为本地目录，用于选择正确的改名处理方式。
    #[serde(default)]
    pub is_directory: bool,
    pub blocked_at: DateTime<Utc>,
    /// openlist 目标路径（拦截时用户选择的目录）
    #[serde(default)]
    pub target_path: String,
    /// 用户已标记为已分卷处理/已解决
    #[serde(default)]
    pub resolved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedFileData {
    pub records: Vec<BlockedFileRecord>,
}

/// 拦截记录的展示视图：原始记录 + 按当前限制规则/配置实时校验的派生状态。
/// 派生字段不落盘，每次读取列表时重新计算。
#[derive(Debug, Clone, Serialize)]
pub struct BlockedFileView {
    #[serde(flatten)]
    pub record: BlockedFileRecord,
    /// 按当前限制（目录名 175 / 文件名 383 / 5GB 开关）重新校验后，是否仍构成拦截
    pub still_blocked: bool,
    /// 重新校验得出的当前拦截原因（旧 reason 文本可能过期，按钮逻辑以此为准）
    pub current_reasons: Vec<BlockedReason>,
    /// 本地文件是否仍存在
    pub file_exists: bool,
}

impl Default for BlockedFileData {
    fn default() -> Self {
        Self { records: vec![] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryConfig {
    #[serde(default = "default_history_retention_days")]
    pub retention_days: u32,
    /// 永久保留历史记录（不按天数清理）
    #[serde(default = "default_true")]
    pub never_clean: bool,
}

fn default_history_retention_days() -> u32 {
    30
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self { retention_days: 30, never_clean: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSyncConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_log_sync_target_path")]
    pub target_path: String,
    #[serde(default = "default_true")]
    pub sync_on_exit: bool,
    /// 定时同步间隔（分钟），0 表示关闭定时同步
    #[serde(default = "default_log_sync_interval")]
    pub sync_interval_minutes: u32,
    #[serde(default)]
    pub use_system_proxy: bool,
    /// 最近一次同步成功时间（RFC3339），用于前端展示
    #[serde(default)]
    pub last_sync_at: Option<String>,
}

fn default_log_sync_interval() -> u32 {
    30
}

fn default_log_sync_target_path() -> String {
    "/本地磁盘/openlist-uploader-logs".to_string()
}

impl Default for LogSyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            username: String::new(),
            password: String::new(),
            token: String::new(),
            target_path: default_log_sync_target_path(),
            sync_on_exit: true,
            sync_interval_minutes: default_log_sync_interval(),
            use_system_proxy: false,
            last_sync_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalLogFileInfo {
    pub name: String,
    pub size: u64,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSyncResult {
    pub total: usize,
    pub success: usize,
    pub failed: usize,
    pub details: Vec<String>,
    /// 最近一次同步成功时间（RFC3339），None 表示从未成功同步
    #[serde(default)]
    pub last_sync_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPage {
    pub tasks: Vec<UploadTask>,
    pub total: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
    /// 基于全量历史记录的统计（不受分页影响）
    #[serde(default)]
    pub stats: Option<HistoryStats>,
}

/// 全量历史统计（今日/本月上传数与字节数、总数、成功数、平均速度）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryStats {
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub total_bytes: u64,
    pub today_count: usize,
    pub today_bytes: u64,
    pub month_bytes: u64,
    pub avg_speed: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub alist: AlistConfig,
    pub upload: UploadConfig,
    pub history: HistoryConfig,
    #[serde(default)]
    pub log_sync: LogSyncConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            alist: AlistConfig::default(),
            upload: UploadConfig::default(),
            history: HistoryConfig::default(),
            log_sync: LogSyncConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueData {
    pub tasks: Vec<UploadTask>,
    pub version: u32,
}

impl Default for QueueData {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            version: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryData {
    pub records: Vec<UploadTask>,
    pub version: u32,
}

impl Default for HistoryData {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            version: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Pending,
    Cleaned,
    Dismissed,
}

/// 已上传完成、等待用户清理的本地文件夹/文件记录（cleanup.json）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupRecord {
    pub id: String,
    /// 批次来源路径（加 delete- 前缀前），作为去重键
    pub original_path: String,
    /// 当前本地路径（改名后为 delete- 路径）
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    /// 批次文件数（单文件为 1）
    pub file_count: u32,
    /// 批次总字节数
    pub total_size: u64,
    pub completed_at: DateTime<Utc>,
    /// 是否已加 delete- 前缀
    pub marked: bool,
    pub status: CleanupStatus,
    #[serde(default)]
    pub cleaned_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CleanupData {
    #[serde(default)]
    pub records: Vec<CleanupRecord>,
}

/// 批次完成判定通过后的摘要，用于生成待清理记录（仅后端使用，不序列化）
#[derive(Debug, Clone)]
pub struct BatchSummary {
    pub file_count: u32,
    pub total_size: u64,
}
