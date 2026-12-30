import { useEffect, useState, useRef, useMemo, useCallback, Fragment } from 'react';
import { useAppStore } from './store/appStore';
import { open, ask } from '@tauri-apps/plugin-dialog';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getVersion } from '@tauri-apps/api/app';
import { isPermissionGranted, requestPermission, sendNotification } from '@tauri-apps/plugin-notification';
import { relaunch } from '@tauri-apps/plugin-process';
import { FolderPicker } from './components/FolderPicker';
import { DEFAULT_APP_CONFIG, normalizeAppConfig, type AddToQueueResult, type AppConfig, type BlockedFileRecord, type BlockedReason, type UploadTask, type LocalLogFileInfo, type LogSyncResult, type CleanupRecord } from './types';
import './App.css';

const FOUR_GB = 4 * 1024 * 1024 * 1024;
const FIVE_GB = 5 * 1024 * 1024 * 1024;

type CompressOpKind = 'compress' | 'rename' | 'requeue';

interface CompressState {
  kind: CompressOpKind;
  phase: 'queued' | 'running';
  percent: number;
}

interface CompressEventPayload {
  file_path: string;
  percent: number;
}

function App() {
  const {
    queue,
    history,
    historyPage,
    cleanupRecords,
    config,
    configLoaded,
    isUploading,
    isLoading,
    alistConnected,
    alistServiceAvailable,
    alistChecking,
    isStopping,
    loadQueue,
    addToFileQueue,
    removeFromQueue,
    clearQueue,
    loadHistory,
    loadHistoryPage,
    clearHistory,
    loadCleanupList,
    cleanupItems,
    dismissCleanupItem,
    retryMarkCleanupItem,
    requeueFailedTasks,
    loadConfig,
    saveConfig,
    startUpload,
    pauseUpload,
    retryUpload,
    uploadSingleTask,
    testConnection,
    setIsUploading,
    startHealthCheck,
    stopHealthCheck,
    login,
  } = useAppStore();

  const [alistPath, setAlistPath] = useState('/');
  const [recentPaths, setRecentPaths] = useState<string[]>(() => {
    try {
      const stored = localStorage.getItem('openlist-uploader:recent-paths')
        ?? localStorage.getItem('alist-uploader:recent-paths');
      if (stored) {
        const parsed = JSON.parse(stored);
        localStorage.removeItem('alist-uploader:recent-paths');
        localStorage.setItem('openlist-uploader:recent-paths', JSON.stringify(parsed));
        return parsed;
      }
      return [];
    } catch {
      return [];
    }
  });

  const addRecentPath = useCallback((path: string) => {
    setRecentPaths(prev => {
      const filtered = prev.filter(p => p !== path);
      const next = [path, ...filtered].slice(0, 8);
      try {
        localStorage.setItem('openlist-uploader:recent-paths', JSON.stringify(next));
      } catch {}
      return next;
    });
  }, []);
  const [activeTab, setActiveTab] = useState<'queue' | 'history' | 'settings' | 'blocked' | 'cleanup'>('queue');
  const [configForm, setConfigForm] = useState<AppConfig>(DEFAULT_APP_CONFIG);
  const [blockedFiles, setBlockedFiles] = useState<BlockedFileRecord[]>([]);
  const [connectionStatus, setConnectionStatus] = useState<'idle' | 'success' | 'error'>('idle');
  const [connectionMessage, setConnectionMessage] = useState('');
  const [uploadPathError, setUploadPathError] = useState('');
  const [showPassword, setShowPassword] = useState(false);
  const [speedLimitCustomMode, setSpeedLimitCustomMode] = useState(false);
  const [speedLimitCustomText, setSpeedLimitCustomText] = useState('');
  const [downloadingUpdate, setDownloadingUpdate] = useState(false);
  const [testingAlist, setTestingAlist] = useState(false);
  const [downloadProgress, setDownloadProgress] = useState(0);
  const [downloadSizeText, setDownloadSizeText] = useState('');
  const [expandedTaskId, setExpandedTaskId] = useState<string | null>(null);
  const [expandedHistoryTaskId, setExpandedHistoryTaskId] = useState<string | null>(null);
  const [expandedBlockedIndex, setExpandedBlockedIndex] = useState<number | null>(null);
  const [compressStates, setCompressStates] = useState<Record<string, CompressState>>({});
  const [queueFilter, setQueueFilter] = useState<'all' | 'pending' | 'uploading'>('all');
  const [queueMenu, setQueueMenu] = useState<{ x: number; y: number; taskId: string } | null>(null);
  const [selectedTaskIds, setSelectedTaskIds] = useState<Set<string>>(new Set());
  const [queueSearchText, setQueueSearchText] = useState('');
  const [queueCurrentPage, setQueueCurrentPage] = useState(1);
  const [queuePageSize] = useState(50);
  const [blockedSearchText, setBlockedSearchText] = useState('');
  const [blockedSortOrder, setBlockedSortOrder] = useState<'desc' | 'asc'>('desc');
  const [autoSaveState, setAutoSaveState] = useState<'idle' | 'saving' | 'saved' | 'error'>('idle');
  const [autoSaveMessage, setAutoSaveMessage] = useState('');
  const [autoSavedAt, setAutoSavedAt] = useState('');

  const [historySelectedIds, setHistorySelectedIds] = useState<Set<string>>(new Set());

  // 队列中待处理/上传中任务的路径键集合：用于在历史记录里派生"已在队列"状态，
  // 无需持久化标记，队列变化即自动反映，重启后依然准确
  const queuedTaskKeys = useMemo(
    () => new Set(queue.filter(t => t.status === 'pending' || t.status === 'uploading').map(t => `${t.file.path}|${t.alist_path}`)),
    [queue]
  );
  const isTaskRequeued = useCallback(
    (task: UploadTask) => task.status === 'failed' && !task.resolved && queuedTaskKeys.has(`${task.file.path}|${task.alist_path}`),
    [queuedTaskKeys]
  );
  const selectableHistoryIds = useMemo(
    () => history.filter(t => t.status === 'failed' && !t.resolved).map(t => t.id),
    [history]
  );
  const allSelectableHistorySelected =
    selectableHistoryIds.length > 0 && selectableHistoryIds.every(id => historySelectedIds.has(id));
  const [historyFilter, setHistoryFilter] = useState<'all' | 'completed' | 'failed'>('all');
  const [historySortOrder, setHistorySortOrder] = useState<'desc' | 'asc'>('desc');
  const [historySearchText, setHistorySearchText] = useState('');
  const [historyCurrentPage, setHistoryCurrentPage] = useState(1);
  const [historyPageSize] = useState(50);
  const [historyRetryStatus, setHistoryRetryStatus] = useState<Record<string, 'idle' | 'queued' | 'error'>>({});
  const [appVersion, setAppVersion] = useState('');
  const [shutdownDeadline, setShutdownDeadline] = useState<string | null>(null);
  const [shutdownCountdown, setShutdownCountdown] = useState('');
  const [logSyncStatus, setLogSyncStatus] = useState<'idle' | 'syncing' | 'success' | 'error'>('idle');
  const [logSyncMessage, setLogSyncMessage] = useState('');
  const [logSyncLoginStatus, setLogSyncLoginStatus] = useState<'idle' | 'success' | 'error'>('idle');
  const [logSyncLoginMessage, setLogSyncLoginMessage] = useState('');
  const [showLogSyncPassword, setShowLogSyncPassword] = useState(false);
  const [localLogFiles, setLocalLogFiles] = useState<LocalLogFileInfo[]>([]);
const historyRetryTimerRef = useRef<Record<string, number>>({});
  const autoLoginRef = useRef(false);
  const configInitializedRef = useRef(false);
  const startupUpdateCheckedRef = useRef(false);
  const alistPathRef = useRef('/');
  const autoSaveTimerRef = useRef<number | null>(null);
  const lastSavedFormRef = useRef<string>('');
  const notifiedTaskIds = useRef<Set<string>>(new Set());
  const compressInFlightRef = useRef<Set<string>>(new Set());

  const normalizeAlistPath = (path: string) => {
    const trimmed = path.trim();
    if (!trimmed || trimmed === '/') return '/';
    const withPrefix = trimmed.startsWith('/') ? trimmed : `/${trimmed}`;
    return withPrefix.replace(/\/+$/, '') || '/';
  };

  const loadBlockedFiles = async () => {
    try {
      const records = await invoke<BlockedFileRecord[]>('get_blocked_files');
      setBlockedFiles(records);
    } catch (error) {
      console.error('Failed to load blocked files:', error);
    }
  };

  const fetchHistoryPage = useCallback(async (page: number, filter: string, search: string, sort: string) => {
    try {
      await loadHistoryPage(page, historyPageSize, filter, search, sort);
      setHistoryCurrentPage(page);
    } catch (error) {
      console.error('Failed to load history page:', error);
    }
  }, [loadHistoryPage, historyPageSize]);

  const removeBlockedFile = async (index: number) => {
    await invoke('remove_blocked_file', { index });
    await loadBlockedFiles();
  };

  const resolveBlockedFile = async (index: number) => {
    await invoke('resolve_blocked_file', { index });
    await loadBlockedFiles();
  };

  const setRecordBusy = (path: string, state: CompressState) => {
    setCompressStates(prev => ({ ...prev, [path]: state }));
  };

  const clearRecordBusy = (path: string) => {
    setCompressStates(prev => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
  };

  const handleSplitCompress = async (record: BlockedFileRecord, index: number) => {
    const pathKey = record.file_path;
    // in-flight 守卫：同一文件路径同时只允许一个压缩操作，防双击/重复触发
    if (compressInFlightRef.current.has(pathKey)) return;
    compressInFlightRef.current.add(pathKey);
    setRecordBusy(pathKey, { kind: 'compress', phase: 'queued', percent: 0 });
    try {
      await writeClientLog(`开始分卷压缩: file=${record.file_path}, target=${record.target_path}`);
      const outDir = await invoke<string>('split_compress_file', { filePath: record.file_path });
      await writeClientLog(`分卷压缩完成: out_dir=${outDir}`);

      // 自动加入上传队列（分卷文件夹 → 原目标路径）
      const result = await addToFileQueue(outDir, record.target_path);
      if (result.warnings.length > 0) {
        window.alert(result.warnings.join('\n'));
      }

      // 标记拦截记录已处理
      await resolveBlockedFile(index);
      await writeClientLog(`分卷压缩并加入队列成功: file=${record.file_path}, out_dir=${outDir}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      // 检测到已有分卷产物 → 弹窗一键清理后自动重新压缩
      if (message.includes('输出目录已存在')) {
        const confirmed = await ask(
          '检测到该文件已有分卷压缩产物（可能因之前重复点击导致损坏）。\n是否自动清理旧产物并重新压缩？',
          { title: '检测到旧分卷产物', kind: 'warning' }
        );
        if (confirmed) {
          await writeClientLog(`用户确认清理旧分卷产物: file=${record.file_path}`);
          try {
            const cleanMsg = await invoke<string>('clean_split_compress_output', { filePath: record.file_path });
            await writeClientLog(`清理完成: ${cleanMsg}`);
            // 重新压缩（复用 handler，但不经过 in-flight 守卫因为 ref 里已有当前 pathKey）
            setRecordBusy(pathKey, { kind: 'compress', phase: 'queued', percent: 0 });
            const outDir2 = await invoke<string>('split_compress_file', { filePath: record.file_path });
            await writeClientLog(`分卷压缩完成: out_dir=${outDir2}`);
            const result2 = await addToFileQueue(outDir2, record.target_path);
            if (result2.warnings.length > 0) {
              window.alert(result2.warnings.join('\n'));
            }
            await resolveBlockedFile(index);
            await writeClientLog(`分卷压缩并加入队列成功: file=${record.file_path}, out_dir=${outDir2}`);
            return;
          } catch (retryError) {
            const retryMsg = retryError instanceof Error ? retryError.message : String(retryError);
            window.alert(`清理后重新压缩失败: ${retryMsg}`);
            await writeClientLog(`清理后重新压缩失败: file=${record.file_path}, error=${retryMsg}`);
            return;
          }
        }
      }
      window.alert(`分卷压缩失败: ${message}`);
      await writeClientLog(`分卷压缩失败: file=${record.file_path}, error=${message}`);
    } finally {
      compressInFlightRef.current.delete(pathKey);
      clearRecordBusy(pathKey);
    }
  };

  const handleRenameAndUpload = async (record: BlockedFileRecord, index: number) => {
    const pathKey = record.file_path;
    if (compressInFlightRef.current.has(pathKey)) return;
    compressInFlightRef.current.add(pathKey);
    setRecordBusy(pathKey, { kind: 'rename', phase: 'running', percent: 0 });
    try {
      await writeClientLog(`开始改名重传: file=${record.file_path}, target=${record.target_path}`);
      const isDirectory = record.is_directory ?? record.file_path.endsWith('-dir');
      const newPath = isDirectory
        ? await invoke<string>('rename_blocked_folder', { folderPath: record.file_path })
        : await invoke<string>('rename_blocked_file', { filePath: record.file_path });
      await writeClientLog(`改名完成: new_path=${newPath}`);

      // 自动加入上传队列
      const result = await addToFileQueue(newPath, record.target_path);
      if (result.warnings.length > 0) {
        window.alert(result.warnings.join('\n'));
      }

      // 标记拦截记录已处理
      await resolveBlockedFile(index);
      await writeClientLog(`改名重传并加入队列成功: original=${record.file_path}, renamed=${newPath}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`改名重传失败: ${message}`);
      await writeClientLog(`改名重传失败: file=${record.file_path}, error=${message}`);
    } finally {
      compressInFlightRef.current.delete(pathKey);
      clearRecordBusy(pathKey);
    }
  };

  const isBlockedTaskQueued = (record: BlockedFileRecord) =>
    queue.some(task => (task.status === 'pending' || task.status === 'uploading') && task.file.path === record.file_path);

  const handleRequeueBlockedFile = async (record: BlockedFileRecord) => {
    const pathKey = record.file_path;
    if (compressInFlightRef.current.has(pathKey) || isBlockedTaskQueued(record)) return;
    compressInFlightRef.current.add(pathKey);
    setRecordBusy(pathKey, { kind: 'requeue', phase: 'running', percent: 0 });
    try {
      await writeClientLog(`开始重新入队误拦截记录: file=${record.file_path}, target=${record.target_path}`);
      const result = await invoke<AddToQueueResult>('requeue_blocked_file', {
        filePath: record.file_path,
        targetPath: record.target_path,
        isDirectory: record.is_directory ?? (record.file_size === 0 && record.file_name.endsWith('-dir')),
      });
      if (result.warnings.length > 0) {
        window.alert(result.warnings.join('\n'));
      }
      await loadQueue();
      await loadBlockedFiles();
      await writeClientLog(`误拦截记录重新入队成功: file=${record.file_path}, target=${record.target_path}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`重新入队失败: ${message}`);
      await writeClientLog(`误拦截记录重新入队失败: file=${record.file_path}, error=${message}`);
    } finally {
      compressInFlightRef.current.delete(pathKey);
      clearRecordBusy(pathKey);
    }
  };

  const clearBlockedFiles = async () => {
    const confirmed = await ask(
      `确定清空全部 ${blockedFiles.length} 条拦截记录？\n未处理的拦截项清空后将无法再使用"改名重传/分卷压缩"快捷处理，此操作不可恢复。`,
      { title: '确认清空', kind: 'warning' }
    );
    if (!confirmed) return;
    await invoke('clear_blocked_files');
    setBlockedFiles([]);
  };

  const handleClearHistory = async () => {
    const confirmed = await ask(
      `确定清空全部上传历史记录？\n此操作不可恢复（不影响本地文件与已上传数据）。`,
      { title: '确认清空', kind: 'warning' }
    );
    if (!confirmed) return;
    await clearHistory();
  };

  const handleCleanupItems = async (ids: string[]) => {
    try {
      const results = await cleanupItems(ids);
      const failures = results.filter(r => !r.success);
      if (failures.length > 0) {
        window.alert(`部分项目清理失败：\n${failures.map(f => f.message).join('\n')}`);
      }
      const successCount = results.filter(r => r.success).length;
      await writeClientLog(`待清理项移入回收站完成: ${successCount}/${ids.length}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`清理失败: ${message}`);
      await writeClientLog(`待清理项清理失败: ${message}`);
    }
  };

  const handleCleanupAll = async () => {
    if (cleanupRecords.length === 0) return;
    const totalSize = cleanupRecords.reduce((sum, r) => sum + (r.total_size || 0), 0);
    const confirmed = await ask(
      `确定将 ${cleanupRecords.length} 个项目（共 ${formatFileSize(totalSize)}）移入回收站？\n\n` +
      '项目将移入系统回收站，可在回收站中恢复。\n注意：超过回收站容量的项目将被直接删除，不会进入回收站。',
      { title: '确认清理', kind: 'warning' }
    );
    if (!confirmed) return;
    await handleCleanupItems(cleanupRecords.map(r => r.id));
  };

  const handleCleanupOne = async (record: CleanupRecord) => {
    await handleCleanupItems([record.id]);
  };

  const handleRetryMarkCleanup = async (record: CleanupRecord) => {
    try {
      await retryMarkCleanupItem(record.id);
      await writeClientLog(`待清理项已加 delete- 前缀: ${record.path}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`标记失败: ${message}`);
    }
  };

  const speedLimitToMBs = (bytesPerSec: number): number =>
    bytesPerSec === 0
      ? 0
      : Math.round(bytesPerSec / 1000000 * 100) / 100;

  const isRootAlistPath = (path: string) => normalizeAlistPath(path) === '/';

  const getRootPathMessage = () => '请选择 OpenList 中的具体目录后再添加或上传文件，根目录 / 仅用于浏览存储入口。';

  const ensureConcreteAlistPath = async (path: string, action: string) => {
    if (!isRootAlistPath(path)) {
      setUploadPathError('');
      return true;
    }

    const message = getRootPathMessage();
    setUploadPathError(message);
    await writeClientLog(`${action} 被拦截: target_path=/, reason=根目录不是具体上传目录`);
    window.alert(message);
    return false;
  };

  useEffect(() => {
    loadQueue();
    fetchHistoryPage(1, 'all', '', 'desc');
    loadBlockedFiles();
    loadCleanupList();
    loadConfig();
    invoke<LocalLogFileInfo[]>('get_local_log_files').then(setLocalLogFiles).catch(() => {});

    // 启动心跳检测
    startHealthCheck();

    // 监听压缩开始事件（拿到串行锁，"排队中" → "压缩中"）
    const unlistenCompressStart = listen<CompressEventPayload>('compress_started', (event) => {
      setCompressStates(prev => {
        const cur = prev[event.payload.file_path];
        if (!cur || cur.kind !== 'compress') return prev;
        return { ...prev, [event.payload.file_path]: { ...cur, phase: 'running', percent: event.payload.percent } };
      });
    });

    // 监听压缩进度事件（事件带 file_path，分发到对应记录）
    const unlistenCompress = listen<CompressEventPayload>('compress_progress', (event) => {
      setCompressStates(prev => {
        const cur = prev[event.payload.file_path];
        if (!cur || cur.kind !== 'compress') return prev;
        return { ...prev, [event.payload.file_path]: { ...cur, phase: 'running', percent: event.payload.percent } };
      });
    });

    // 监听文件拖拽事件
    let unlistenFn: (() => void) | null = null;

    const setupDragDrop = async () => {
      try {
        const unlisten = await getCurrentWebview().onDragDropEvent(async (event) => {
          if (event.payload.type === 'drop') {
            const paths = event.payload.paths;
            if (Array.isArray(paths)) {
              const targetPath = alistPathRef.current;
              if (!(await ensureConcreteAlistPath(targetPath, '拖拽添加文件'))) {
                return;
              }
              await writeClientLog(`拖拽添加文件: count=${paths.length}, target_path=${targetPath}`);

              // 拖拽时确认目标路径
              const confirmMsg = paths.length === 1
                ? `确认上传到以下目标路径？\n\n${targetPath}/`
                : `确认上传 ${paths.length} 个项目到以下目标路径？\n\n${targetPath}/`;
              const confirmed = await ask(confirmMsg, { title: '确认上传目标', kind: 'info' });
              if (!confirmed) {
                await writeClientLog('用户取消了拖拽上传');
                return;
              }
              for (const filePath of paths) {
                try {
                  const result = await addToFileQueue(filePath, targetPath);
                  if (result.warnings.length > 0) {
                    window.alert(result.warnings.join('\n'));
                    await writeClientLog(`拖拽添加文件触发大文件提示: warning_count=${result.warnings.length}`);
                  }
                  await writeClientLog(`拖拽文件已加入队列: file_path=${filePath}, target_path=${targetPath}`);
                } catch (error) {
                  const message = error instanceof Error ? error.message : String(error);
                  await writeClientLog(`拖拽文件加入队列失败: file_path=${filePath}, target_path=${targetPath}, error=${message}`);
                  window.alert(message);
                  console.error('Failed to add file:', error);
                }
              }
            }
          }
        });

        unlistenFn = unlisten;
      } catch (error) {
        console.error('Failed to setup drag drop:', error);
      }
    };

    setupDragDrop();

    return () => {
      stopHealthCheck();
      unlistenCompress.then(fn => fn());
      unlistenCompressStart.then(fn => fn());
      if (unlistenFn) {
        unlistenFn();
      }
      Object.values(historyRetryTimerRef.current).forEach(window.clearTimeout);
    };
 }, [loadQueue, loadHistory, loadConfig, startHealthCheck, stopHealthCheck, addToFileQueue]);

  useEffect(() => {
    getVersion().then(setAppVersion).catch(() => {});
  }, []);

 useEffect(() => {
    const normalizedConfig = normalizeAppConfig(config);
    setConfigForm(normalizedConfig);
    lastSavedFormRef.current = JSON.stringify(normalizedConfig);
    // 判断当前上传限速值是否在预设选项中，否则启用自定义模式
    const mb_s = speedLimitToMBs(normalizedConfig.upload.speed_limit);
    const presets = [0, 1, 2, 5, 10];
    setSpeedLimitCustomMode(!presets.includes(mb_s));
    setSpeedLimitCustomText(mb_s === 0 ? '' : String(mb_s));

    if (configLoaded && !configInitializedRef.current) {
      const savedPath = normalizeAlistPath(normalizedConfig.upload.last_alist_path || '/');
      setAlistPath(savedPath);
      alistPathRef.current = savedPath;
      setUploadPathError(isRootAlistPath(savedPath) ? getRootPathMessage() : '');
      configInitializedRef.current = true;
      writeClientLog(`恢复上次上传目标目录: target_path=${savedPath}`);
    }
    
    // 自动登录逻辑 - 只执行一次
    const performAutoLogin = async () => {
      // 使用 ref 确保自动登录只执行一次
      if (autoLoginRef.current) {
        return;
      }
      
      if (configLoaded && normalizedConfig.alist.auto_login && 
          normalizedConfig.alist.username && 
          normalizedConfig.alist.password && 
          normalizedConfig.alist.base_url) {
        autoLoginRef.current = true;
        try {
          await writeClientLog(`自动登录: base_url=${normalizedConfig.alist.base_url}, username=${normalizedConfig.alist.username}`);
          // 如果配置了 exe_path，先加速等待 openlist 就绪
          if (normalizedConfig.alist.exe_path) {
            await writeClientLog('检测到 exe_path 配置，加速等待 OpenList 就绪');
            await useAppStore.getState().fastCheckHealth();
          }
          await login(normalizedConfig.alist.base_url, normalizedConfig.alist.username, normalizedConfig.alist.password);
          await writeClientLog('自动登录成功');
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          await writeClientLog(`自动登录失败: ${message}`);
          console.error('Auto login failed:', error);
          // 登录失败后不重试，避免无限循环
        }
      }
    };

    performAutoLogin();
  }, [config, configLoaded]);

  // 启动时自动检查更新（可关闭，默认开启）
  useEffect(() => {
    if (!configLoaded || startupUpdateCheckedRef.current) return;
    startupUpdateCheckedRef.current = true;
    const normalizedConfig = normalizeAppConfig(config);
    if (!normalizedConfig.upload.check_update_on_startup) return;

    (async () => {
      try {
        const version = await invoke<string | null>('check_update_no_proxy');
        if (!version) return;
        const confirmed = await ask(`发现新版本 ${version}，是否下载安装？`, {
          title: '发现新版本',
          kind: 'info',
        });
        if (!confirmed) return;

        setDownloadingUpdate(true);
        setDownloadProgress(0);
        setDownloadSizeText('正在下载更新（不走系统代理）...');

        await invoke('download_and_install_update_no_proxy');

        setDownloadingUpdate(false);
        await writeClientLog('更新已安装，即将重启');
        await relaunch();
      } catch (error) {
        setDownloadingUpdate(false);
        const message = error instanceof Error ? error.message : String(error);
        await writeClientLog(`启动检查更新失败: ${message}`);
      }
    })();
  }, [configLoaded, config]);

  useEffect(() => {
    if (!isUploading) return;

    const intervalId = window.setInterval(async () => {
      try {
        await loadQueue();
        await fetchHistoryPage(historyCurrentPage, historyFilter, historySearchText, historySortOrder);
        await loadCleanupList();
        const backendUploading = await invoke<boolean>('get_is_uploading');
       if (!backendUploading) {
         setIsUploading(false);
         await writeClientLog('上传调度器已停止，前端关闭上传中状态');

          // 收尾刷新：调度器停止瞬间可能刚完成任务并移出队列，强制再拉一次避免残留“上传中”
          await loadQueue();
          await fetchHistoryPage(historyCurrentPage, historyFilter, historySearchText, historySortOrder);
          await loadCleanupList();

          const shutdownState = await invoke<string | null>('get_shutdown_state');
          if (shutdownState) {
            setShutdownDeadline(shutdownState);
          }
       }
        const latestQueue = useAppStore.getState().queue;

        // 检测新完成的任务，发送系统通知
        const notifyOnComplete = useAppStore.getState().config.upload.notify_on_complete;
        if (notifyOnComplete) {
          const perm = await isPermissionGranted();
          if (!perm) {
            await requestPermission();
          }
          for (const task of latestQueue) {
            if (task.status === 'completed' && !notifiedTaskIds.current.has(task.id)) {
              notifiedTaskIds.current.add(task.id);
              sendNotification({ title: '上传完成', body: `文件 ${task.file.name} 上传成功` });
            }
            if (task.status === 'failed' && !notifiedTaskIds.current.has(task.id)) {
              notifiedTaskIds.current.add(task.id);
              sendNotification({ title: '上传失败', body: `${task.file.name}: ${task.error || '未知错误'}` });
            }
          }
        }
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        await writeClientLog(`上传队列刷新失败: ${message}`);
      }
    }, 1000);

    return () => window.clearInterval(intervalId);
  }, [isUploading, loadQueue, historyCurrentPage, historyFilter, historySearchText, historySortOrder, fetchHistoryPage, setIsUploading]);

  // 队列右键菜单：点击空白处/滚动/缩放/按 Esc 时关闭
  useEffect(() => {
    if (!queueMenu) return;
    const close = () => setQueueMenu(null);
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
    };
    window.addEventListener('click', close);
    window.addEventListener('contextmenu', close);
    window.addEventListener('scroll', close, true);
    window.addEventListener('resize', close);
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('click', close);
      window.removeEventListener('contextmenu', close);
      window.removeEventListener('scroll', close, true);
      window.removeEventListener('resize', close);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [queueMenu]);

  // 切换历史筛选/页码/搜索/排序时清空多选
  useEffect(() => {
    setHistorySelectedIds(new Set());
  }, [historyFilter, historyCurrentPage, historySearchText, historySortOrder]);

  // 关机倒计时
  useEffect(() => {
    if (!shutdownDeadline) return;

    const updateCountdown = () => {
      const deadline = new Date(shutdownDeadline).getTime();
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        setShutdownCountdown('正在关机...');
        return;
      }
      const minutes = Math.floor(remaining / 60000);
      const seconds = Math.floor((remaining % 60000) / 1000);
      setShutdownCountdown(`${minutes}:${seconds.toString().padStart(2, '0')}`);
    };

    updateCountdown();
    const intervalId = window.setInterval(updateCountdown, 1000);
    return () => window.clearInterval(intervalId);
  }, [shutdownDeadline]);

 const handleCancelShutdown = async () => {
   try {
     await invoke('cancel_shutdown');
     setShutdownDeadline(null);
     setShutdownCountdown('');
   } catch (error) {
     console.error('取消关机失败:', error);
   }
 };

  const handleOpenFileLocation = async (filePath: string) => {
    try {
      await invoke('open_file_location', { filePath });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`打开文件所在目录失败: ${message}`);
    }
  };

  // 设置页实时自动保存：表单变更后防抖 800ms 持久化；与最近一次已保存内容一致时跳过（含加载/保存后回填）
  useEffect(() => {
    if (!configLoaded) return;
    const serialized = JSON.stringify(normalizeAppConfig(configForm));
    if (serialized === lastSavedFormRef.current) return;
    if (autoSaveTimerRef.current) {
      window.clearTimeout(autoSaveTimerRef.current);
    }
    autoSaveTimerRef.current = window.setTimeout(async () => {
      try {
        setAutoSaveState('saving');
        await saveConfig(normalizeAppConfig(configForm));
        lastSavedFormRef.current = JSON.stringify(normalizeAppConfig(configForm));
        setAutoSavedAt(new Date().toLocaleTimeString());
        setAutoSaveState('saved');
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        setAutoSaveMessage(message);
        setAutoSaveState('error');
        await writeClientLog(`配置自动保存失败: ${message}`);
      }
    }, 800);
    return () => {
      if (autoSaveTimerRef.current) {
        window.clearTimeout(autoSaveTimerRef.current);
      }
    };
  }, [configForm, configLoaded, saveConfig]);

  const persistAlistPath = (path: string) => {
    const normalizedPath = normalizeAlistPath(path);
    setAlistPath(normalizedPath);
    alistPathRef.current = normalizedPath;
    setUploadPathError(isRootAlistPath(normalizedPath) ? getRootPathMessage() : '');
    // 只更新表单，持久化由设置页实时自动保存完成（避免从 store 旧值合并、覆盖未保存的编辑）
    setConfigForm(current => normalizeAppConfig({
      ...current,
      upload: { ...current.upload, last_alist_path: normalizedPath },
    }));
  };

  const handleSelectFiles = async () => {
    try {
      if (!(await ensureConcreteAlistPath(alistPathRef.current, '选择文件'))) {
        return;
      }

      const selected = await open({
        multiple: true,
      });
      
      if (selected) {
        const files = Array.isArray(selected) ? selected : [selected];
        const targetPath = alistPathRef.current;
        await writeClientLog(`文件选择添加队列: count=${files.length}, target_path=${targetPath}`);
        const warnings: string[] = [];
        for (const file of files) {
          const result = await addToFileQueue(file, targetPath);
          warnings.push(...result.warnings);
          await writeClientLog(`选择文件已加入队列: file_path=${file}, target_path=${targetPath}`);
        }
        if (warnings.length > 0) {
          window.alert(warnings.join('\n'));
          await writeClientLog(`选择文件触发大文件提示: warning_count=${warnings.length}`);
        }
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      await writeClientLog(`选择文件加入队列失败: target_path=${alistPathRef.current}, error=${message}`);
      window.alert(message);
      console.error('Failed to select files:', error);
    }
  };

 const handleStartUpload = async () => {
   const rootTargetTask = queue.find(task => isRootAlistPath(task.alist_path));
   setShutdownDeadline(null);
   setShutdownCountdown('');
   if (rootTargetTask) {
      const message = `队列中存在目标目录为 / 的任务：${rootTargetTask.file.name}。请删除该任务后选择具体目录重新添加。`;
      setUploadPathError(message);
      await writeClientLog(`开始上传被拦截: task_id=${rootTargetTask.id}, file=${rootTargetTask.file.name}, target_path=/`);
      window.alert(message);
      return;
    }

    await startUpload();
  };

  const handlePauseUpload = async () => {
    await pauseUpload();
  };

  const handleUploadSingleTask = async (taskId: string) => {
    setQueueMenu(null);
    try {
      await uploadSingleTask(taskId);
      await writeClientLog(`单文件上传: task_id=${taskId}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      await writeClientLog(`单文件上传启动失败: task_id=${taskId}, error=${message}`);
      window.alert(message);
    }
  };

  const handleHistoryResolve = async (task: UploadTask) => {
    try {
      await invoke('resolve_history_task', { taskId: task.id });
      await writeClientLog(`历史记录标记已处理: task_id=${task.id}, file=${task.file.path}`);
      await loadHistoryPage(historyCurrentPage, historyPageSize, historyFilter, historySearchText, historySortOrder);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`标记失败: ${message}`);
    }
  };

  const handleRequeueAllFailed = async () => {
    try {
      const result = await requeueFailedTasks();
      const summary = `重新入队 ${result.requeued} 条；已在队列跳过 ${result.skipped_in_queue} 条；本地文件缺失跳过 ${result.skipped_missing} 条`;
      await writeClientLog(`批量重试历史失败记录: ${summary}`);
      await loadQueue();
      window.alert(summary);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`批量重试失败: ${message}`);
      await writeClientLog(`批量重试历史失败记录出错: ${message}`);
    }
  };

  const toggleHistorySelect = (taskId: string) => {
    setHistorySelectedIds(prev => {
      const next = new Set(prev);
      if (next.has(taskId)) {
        next.delete(taskId);
      } else {
        next.add(taskId);
      }
      return next;
    });
  };

  const toggleHistorySelectAll = () => {
    setHistorySelectedIds(prev => {
      const next = new Set(prev);
      if (allSelectableHistorySelected) {
        selectableHistoryIds.forEach(id => next.delete(id));
      } else {
        selectableHistoryIds.forEach(id => next.add(id));
      }
      return next;
    });
  };

  const handleRequeueSelectedFailed = async () => {
    const ids = Array.from(historySelectedIds);
    if (ids.length === 0) return;
    try {
      const result = await requeueFailedTasks(ids);
      const summary = `已重试选中 ${result.requeued} 条；已在队列跳过 ${result.skipped_in_queue} 条；本地文件缺失跳过 ${result.skipped_missing} 条`;
      await writeClientLog(`重试选中历史失败记录: ${summary}`);
      await loadQueue();
      await fetchHistoryPage(historyCurrentPage, historyFilter, historySearchText, historySortOrder);
      setHistorySelectedIds(new Set());
      window.alert(summary);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`重试选中失败: ${message}`);
      await writeClientLog(`重试选中历史失败记录出错: ${message}`);
    }
  };

  const handleHistoryRetry = async (task: UploadTask) => {    try {
      await writeClientLog(`历史记录重试: file=${task.file.path}, alist_path=${task.alist_path}`);
      const result = await addToFileQueue(task.file.path, task.alist_path);
      if (result.warnings.length > 0) {
        window.alert(result.warnings.join('\n'));
      }
      setHistoryRetryStatus(prev => ({ ...prev, [task.id]: 'queued' }));
      const timerId = window.setTimeout(() => {
        setHistoryRetryStatus(prev => {
          const next = { ...prev };
          delete next[task.id];
          return next;
        });
      }, 3000);
      historyRetryTimerRef.current[task.id] = timerId;
      await writeClientLog(`历史记录重试成功: file=${task.file.path}, alist_path=${task.alist_path}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      await writeClientLog(`历史记录重试失败: ${message}`);
      setHistoryRetryStatus(prev => ({ ...prev, [task.id]: 'error' }));
      window.alert(`重试失败: ${message}`);
      const timerId = window.setTimeout(() => {
        setHistoryRetryStatus(prev => {
          const next = { ...prev };
          delete next[task.id];
          return next;
        });
      }, 3000);
      historyRetryTimerRef.current[task.id] = timerId;
    }
  };

  const writeClientLog = async (message: string) => {
    try {
      console.log('[client_log]', message);
      await invoke('write_client_log', { message });
    } catch (error) {
      console.error('[client_log_failed]', error);
    }
  };

  const handleTestConnection = async () => {
    await writeClientLog(`点击测试连接: base_url=${configForm.alist.base_url}, username=${configForm.alist.username}, has_token=${Boolean(configForm.alist.token)}`);

    try {
      const success = await testConnection(configForm);
      setConnectionStatus(success ? 'success' : 'error');
      setConnectionMessage(success ? 'Token 有效，连接成功' : 'Token 无效或未登录，请先点击登录获取 Token');
      await writeClientLog(`测试连接完成: success=${success}`);
      setTimeout(() => setConnectionStatus('idle'), 5000);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setConnectionStatus('error');
      setConnectionMessage(message);
      await writeClientLog(`测试连接异常: ${message}`);
      setTimeout(() => setConnectionStatus('idle'), 5000);
    }
  };

  const handleTestNotification = async () => {
    const notification = configForm.upload.notification;
    if (!notification || !notification.enabled) {
      window.alert('请先启用失败通知');
      return;
    }
    if (!notification.webhook_url.trim()) {
      window.alert('请先填写 Webhook URL');
      return;
    }
    await writeClientLog(`点击测试通知: has_webhook=${Boolean(notification.webhook_url)}, channels=${notification.channels.join(',')}`);
    try {
      await invoke('test_notification', { config: notification });
      await writeClientLog('测试通知发送成功');
      window.alert('测试通知发送成功，请检查飞书机器人消息');
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      await writeClientLog(`测试通知发送失败: ${message}`);
      window.alert(`测试通知发送失败: ${message}`);
    }
  };

  const handleCheckUpdate = async () => {
    await writeClientLog('点击检查更新');
    try {
      const version = await invoke<string | null>('check_update_no_proxy');
      if (version) {
        const confirmed = await ask(`发现新版本 ${version}，是否下载安装？`, {
          title: '发现新版本',
          kind: 'info',
        });
        if (!confirmed) {
          return;
        }

        setDownloadingUpdate(true);
        setDownloadProgress(0);
        setDownloadSizeText('正在下载更新（不走系统代理）...');

        await invoke('download_and_install_update_no_proxy');

        setDownloadingUpdate(false);
        await writeClientLog('更新已安装，即将重启');
        await relaunch();
      } else {
        window.alert('已是最新版本');
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setDownloadingUpdate(false);
      await writeClientLog(`检查更新失败: ${message}`);
      window.alert(`检查更新失败: ${message}`);
    }
  };

  const loadLocalLogFiles = async () => {
    try {
      const files = await invoke<LocalLogFileInfo[]>('get_local_log_files');
      setLocalLogFiles(files);
    } catch (error) {
      console.error('Failed to load local log files:', error);
    }
  };

  const handleOpenLogFolder = async () => {
    try {
      const logDir = await invoke<string>('get_log_dir');
      const target = logDir.endsWith('\\') ? logDir : logDir + '\\';
      await invoke('open_file_location', { filePath: target });
      await writeClientLog(`打开日志目录: ${target}`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      window.alert(`打开日志目录失败: ${message}`);
    }
  };

  const handleLogSyncLogin = async () => {
    const ls = configForm.log_sync;
    if (!ls || !ls.base_url || !ls.username || !ls.password) {
      setLogSyncLoginStatus('error');
      setLogSyncLoginMessage('请填写地址、用户名和密码');
      setTimeout(() => setLogSyncLoginStatus('idle'), 5000);
      return;
    }
    await writeClientLog(`日志同步登录: base_url=${ls.base_url}, username=${ls.username}`);
    try {
      const token = await invoke<string>('log_sync_login', { config: ls });
      setLogSyncLoginStatus('success');
      setLogSyncLoginMessage(`登录成功，Token 已缓存`);
      setConfigForm(prev => ({
        ...prev,
        log_sync: { ...prev.log_sync!, token },
      }));
      await writeClientLog('日志同步登录成功');
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setLogSyncLoginStatus('error');
      setLogSyncLoginMessage(message);
      await writeClientLog(`日志同步登录失败: ${message}`);
    }
    setTimeout(() => { setLogSyncLoginStatus('idle'); setLogSyncLoginMessage(''); }, 5000);
  };

  const handleSyncLogs = async () => {
    const ls = configForm.log_sync;
    if (!ls || !ls.base_url) {
      setLogSyncStatus('error');
      setLogSyncMessage('请先填写日志 OpenList 服务地址');
      setTimeout(() => setLogSyncStatus('idle'), 5000);
      return;
    }
    setLogSyncStatus('syncing');
    setLogSyncMessage('正在同步...');
    await writeClientLog(`手动同步日志: base_url=${ls.base_url}, target_path=${ls.target_path}`);
    try {
      const result = await invoke<LogSyncResult>('sync_logs', { config: ls });
      if (result.failed === 0) {
        setLogSyncStatus('success');
        setLogSyncMessage(`同步完成: ${result.success}/${result.total} 个文件成功`);
      } else {
        setLogSyncStatus('error');
        setLogSyncMessage(`同步完成: 成功 ${result.success}/${result.total}，失败 ${result.failed}`);
      }
      await writeClientLog(`日志同步结果: total=${result.total}, success=${result.success}, failed=${result.failed}`);
      if (result.last_sync_at) {
        setConfigForm(prev => ({
          ...prev,
          log_sync: { ...prev.log_sync!, last_sync_at: result.last_sync_at },
        }));
      }
      await loadLocalLogFiles();
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      setLogSyncStatus('error');
      setLogSyncMessage(`同步失败: ${message}`);
      await writeClientLog(`日志同步失败: ${message}`);
    }
    setTimeout(() => { setLogSyncStatus('idle'); setLogSyncMessage(''); }, 8000);
  };

  const formatTaskProgress = (progress: number) => {
    const value = Math.max(0, Math.min(100, Number.isFinite(progress) ? progress : 0));
    return Number.isInteger(value) ? `${value}` : value.toFixed(1);
  };

  const formatFileSize = (bytes: number) => {
    const units = ['B', 'KB', 'MB', 'GB'];
    let size = bytes;
    let unitIndex = 0;
    while (size >= 1024 && unitIndex < units.length - 1) {
      size /= 1024;
      unitIndex++;
    }
    return `${size.toFixed(2)} ${units[unitIndex]}`;
  };

  const formatBlockedReason = (reason: BlockedReason, fileName: string) => {
    if (reason.kind === 'name_too_long') {
      return `文件名过长，115Crypt 文件名限制 ${reason.limit_bytes} 字节，当前 ${reason.actual_bytes} 字节: ${reason.segment}`;
    }
    if (reason.kind === 'target_path_too_long') {
      return `目标目录名过长，115Crypt 目录名限制 ${reason.limit_bytes} 字节，当前 ${reason.actual_bytes} 字节: ${reason.segment}`;
    }
    return `文件大小超限，115 网盘非会员单个文件最大支持 ${formatFileSize(reason.limit_bytes)}，当前 ${formatFileSize(reason.actual_bytes)}，${fileName} 已阻止加入上传队列。`;
  };

  const formatDuration = (seconds: number) => {
    if (seconds < 60) return `${seconds}s`;
    const m = Math.floor(seconds / 60);
    const s = seconds % 60;
    return s > 0 ? `${m}m ${s}s` : `${m}m`;
  };

  const formatSpeed = (bytesPerSec: number) => {
    if (bytesPerSec <= 0) return '';
    const units = ['B/s', 'KB/s', 'MB/s', 'GB/s'];
    let speed = bytesPerSec;
    let unitIndex = 0;
    while (speed >= 1024 && unitIndex < units.length - 1) {
      speed /= 1024;
      unitIndex++;
    }
    return `${speed.toFixed(2)} ${units[unitIndex]}`;
  };

  const totalUploadSpeed = queue
    .filter(t => t.status === 'uploading')
    .reduce((sum, t) => sum + (t.speed || 0), 0);

  const queueStats = useMemo(() => {
    const total = queue.length;
    const pending = queue.filter(t => t.status === 'pending');
    const uploading = queue.filter(t => t.status === 'uploading');
    const pendingBytes = pending.reduce((sum, t) => sum + (t.file.size || 0), 0);
    const uploadingBytes = uploading.reduce((sum, t) => sum + (t.file.size || 0), 0);
    const allBytes = queue.reduce((sum, t) => sum + (t.file.size || 0), 0);
    return { total, pending: pending.length, uploading: uploading.length, pendingBytes, uploadingBytes, allBytes };
  }, [queue]);

  const historyStats = useMemo(() => {
    // 优先使用后端基于全量历史计算的统计（不受分页影响）
    const backendStats = historyPage?.stats;
    if (backendStats) {
      return {
        total: backendStats.total,
        completed: backendStats.completed,
        failed: backendStats.failed,
        successRate: backendStats.total > 0 ? Math.round((backendStats.completed / backendStats.total) * 100) : 0,
        totalBytes: backendStats.total_bytes,
        monthBytes: backendStats.month_bytes,
        todayCount: backendStats.today_count,
        todayBytes: backendStats.today_bytes,
        avgSpeed: backendStats.avg_speed,
      };
    }
    // 回退：基于当前页数据估算（旧后端兼容）
    const total = historyPage?.total ?? history.length;
    const completed = history.filter(t => t.status === 'completed');
    const failed = history.filter(t => t.status === 'failed');
    const successRate = total > 0 ? Math.round((completed.length / total) * 100) : 0;
    const totalBytes = completed.reduce((sum, t) => sum + (t.file.size || 0), 0);

    const now = new Date();
    const monthStart = new Date(now.getFullYear(), now.getMonth(), 1);
    const thisMonth = completed.filter(t => {
      if (!t.end_time) return false;
      return new Date(t.end_time) >= monthStart;
    });
    const monthBytes = thisMonth.reduce((sum, t) => sum + (t.file.size || 0), 0);

    const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate());
    const todayCompleted = completed.filter(t => {
      if (!t.end_time) return false;
      return new Date(t.end_time) >= todayStart;
    });
    const todayCount = todayCompleted.length;
    const todayBytes = todayCompleted.reduce((sum, t) => sum + (t.file.size || 0), 0);

    const totalDuration = completed.reduce((sum, t) => sum + (t.duration || 0), 0);
    const avgSpeed = totalDuration > 0 ? totalBytes / totalDuration : 0;

    return { total, completed: completed.length, failed: failed.length, successRate, totalBytes, monthBytes, todayCount, todayBytes, avgSpeed };
  }, [history, historyPage]);

  const formatDateTime = (isoString?: string) => {
    if (!isoString) return '-';
    return new Date(isoString).toLocaleString('zh-CN');
  };

  const hasRootTargetInQueue = queue.some(task => isRootAlistPath(task.alist_path));

  const filteredQueue = useMemo(() => {
    let result = queueFilter === 'all' ? queue : queue.filter(t => t.status === queueFilter);
    if (queueSearchText.trim()) {
      const q = queueSearchText.trim().toLowerCase();
      result = result.filter(t => t.file.name.toLowerCase().includes(q));
    }
    return result;
  }, [queue, queueFilter, queueSearchText]);

  // 过滤条件变化时重置到第一页
  useEffect(() => {
    setQueueCurrentPage(1);
  }, [queueFilter, queueSearchText, queue.length]);

  const queueTotalPages = Math.max(1, Math.ceil(filteredQueue.length / queuePageSize));
  const pagedQueue = useMemo(() => {
    const start = (queueCurrentPage - 1) * queuePageSize;
    return filteredQueue.slice(start, start + queuePageSize);
  }, [filteredQueue, queueCurrentPage, queuePageSize]);

  const filteredBlockedFiles = useMemo(() => {
    let result = [...blockedFiles];
    if (blockedSearchText.trim()) {
      const q = blockedSearchText.trim().toLowerCase();
      result = result.filter(r => r.file_name.toLowerCase().includes(q) || r.file_path.toLowerCase().includes(q));
    }
    result.sort((a, b) => {
      const ta = new Date(a.blocked_at).getTime();
      const tb = new Date(b.blocked_at).getTime();
      return blockedSortOrder === 'desc' ? tb - ta : ta - tb;
    });
    // 已处理的记录排到后面
    result.sort((a, b) => Number(a.resolved) - Number(b.resolved));
    return result;
  }, [blockedFiles, blockedSearchText, blockedSortOrder]);

  const blockedStats = useMemo(() => {
    const unresolved = blockedFiles.filter(record => !record.resolved);
    const requeueReady = unresolved.filter(record => record.still_blocked === false && record.file_exists !== false).length;
    const missing = unresolved.filter(record => record.still_blocked === false && record.file_exists === false).length;
    const stillBlocked = unresolved.filter(record => record.still_blocked !== false).length;
    return { unresolved: unresolved.length, requeueReady, missing, stillBlocked };
  }, [blockedFiles]);

  const allFilteredSelected = filteredQueue.length > 0 && filteredQueue.every(t => selectedTaskIds.has(t.id));

  const handleBatchDelete = async () => {
    const ids = Array.from(selectedTaskIds);
    for (const id of ids) {
      await removeFromQueue(id);
    }
    setSelectedTaskIds(new Set());
  };

  const toggleSelect = (id: string) => {
    setSelectedTaskIds(prev => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const toggleSelectAll = () => {
    if (allFilteredSelected) {
      setSelectedTaskIds(new Set());
    } else {
      setSelectedTaskIds(new Set(filteredQueue.map(t => t.id)));
    }
  };

  if (isLoading) {
    return <div className="loading">加载中...</div>;
  }

  return (
    <div className="app">
      <header className="app-header">
        <h1>OpenList 上传管理器</h1>
        <nav className="app-nav">
          <button
            className={activeTab === 'queue' ? 'active' : ''}
            onClick={() => setActiveTab('queue')}
          >
            待上传队列 ({queue.length})
          </button>
          <button
            className={activeTab === 'history' ? 'active' : ''}
            onClick={() => setActiveTab('history')}
          >
            历史记录 ({history.length})
          </button>
          <button
            className={activeTab === 'blocked' ? 'active' : ''}
            onClick={() => { setActiveTab('blocked'); loadBlockedFiles(); }}
          >
            拦截记录 ({blockedFiles.length})
          </button>
          <button
            className={activeTab === 'cleanup' ? 'active' : ''}
            onClick={() => { setActiveTab('cleanup'); loadCleanupList(); }}
          >
            待清理 ({cleanupRecords.length})
          </button>
          <button
            className={activeTab === 'settings' ? 'active' : ''}
            onClick={() => setActiveTab('settings')}
          >
            设置
          </button>
        </nav>
        <div className="header-status">
          <div className="alist-status">
            <span className={`status-dot ${alistChecking ? 'checking' : alistServiceAvailable && alistConnected ? 'connected' : alistServiceAvailable ? 'warning' : 'disconnected'}`} />
            <span className="status-label">
              {alistChecking ? '检测中...' : alistServiceAvailable && alistConnected ? 'OpenList 已连接' : alistServiceAvailable ? 'OpenList 已启动，未登录' : 'OpenList 服务不可用'}
            </span>
          </div>
          <span className={`status-indicator ${isUploading ? 'active' : ''}`}>
            {isUploading && totalUploadSpeed > 0
              ? `上传中 ${formatSpeed(totalUploadSpeed)}`
              : isUploading
                ? '上传中'
                : '空闲'}
          </span>
        </div>
      </header>

      <main className="app-content">
        {activeTab === 'queue' && (
          <div className="queue-tab">
            {queueMenu && (
              <div
                className="queue-context-menu"
                style={{ left: queueMenu.x, top: queueMenu.y }}
                onClick={(e) => e.stopPropagation()}
                onContextMenu={(e) => { e.preventDefault(); e.stopPropagation(); }}
              >
                <button
                  type="button"
                  className="queue-context-item"
                  onClick={() => handleUploadSingleTask(queueMenu.taskId)}
                >
                  只上传此文件
                </button>
              </div>
            )}
            <div className="queue-toolbar">
              <div className="target-path-panel">
                <div className="target-path-header">
                  <span className="target-step">上传位置</span>
                </div>
                <div className="upload-path-bar">
                  <FolderPicker
                    value={alistPath}
                    onChange={persistAlistPath}
                    recentPaths={recentPaths}
                    onAddRecentPath={addRecentPath}
                  />
                </div>
                <div className="target-path-hint">
                  之后选择或拖拽的文件都会加入此目录；已加入队列的任务保留各自目标路径。
                </div>
                {uploadPathError && (
                  <div className="target-path-error">
                    {uploadPathError}
                  </div>
                )}
                {hasRootTargetInQueue && (
                  <div className="target-path-error">
                    队列中存在目标目录为 / 的任务，请删除后选择具体目录重新添加。
                  </div>
                )}
              </div>
              <div className="toolbar-actions">
                <button
                  onClick={handleSelectFiles}
                  disabled={isRootAlistPath(alistPath)}
                  title={isRootAlistPath(alistPath) ? '请先选择具体目录作为上传目标' : undefined}
                >
                  选择文件
                </button>
                {!isUploading ? (
                  <button 
                    onClick={handleStartUpload} 
                    disabled={queue.length === 0 || hasRootTargetInQueue}
                    className="primary"
                    title={hasRootTargetInQueue ? '队列中存在目标目录为 / 的任务，请删除后重新添加' : undefined}
                  >
                    开始上传
                  </button>
                ) : isStopping ? (
                  <button disabled className="warning disabled">
                    停止中...
                  </button>
                ) : (
                  <button onClick={handlePauseUpload} className="warning">
                    停止队列
                  </button>
                )}
                <button onClick={clearQueue} disabled={queue.length === 0 || isUploading}>
                  清空队列
                </button>
                {selectedTaskIds.size > 0 && (
                  <button onClick={handleBatchDelete} className="danger small">
                    删除选中 ({selectedTaskIds.size})
                  </button>
                )}
              </div>
              <div className="queue-filter">
                <button
                  type="button"
                  className={queueFilter === 'all' ? 'active' : ''}
                  onClick={() => setQueueFilter('all')}
                >
                  全部 ({queue.length})
                </button>
                <button
                  type="button"
                  className={queueFilter === 'pending' ? 'active' : ''}
                  onClick={() => setQueueFilter('pending')}
                >
                  等待中 ({queue.filter(t => t.status === 'pending').length})
                </button>
                <button
                  type="button"
                  className={queueFilter === 'uploading' ? 'active' : ''}
                  onClick={() => setQueueFilter('uploading')}
                >
                  上传中 ({queue.filter(t => t.status === 'uploading').length})
                </button>
                <div className="history-search-wrapper">
                  <input
                    type="text"
                    placeholder="搜索文件名..."
                    value={queueSearchText}
                    onChange={(e) => setQueueSearchText(e.target.value)}
                    onKeyDown={(e) => { if (e.key === 'Escape' && queueSearchText) { e.preventDefault(); setQueueSearchText(''); } }}
                    className="history-search-input"
                  />
                  {queueSearchText && (
                    <button
                      type="button"
                      className="history-search-clear"
                      onClick={() => setQueueSearchText('')}
                      title="清空搜索内容"
                    >
                      ✕
                    </button>
                  )}
                </div>
              </div>
              {isStopping && (
                <div className="stopping-notice">
                  等待当前文件上传完成后停止...
                </div>
              )}
              {queueStats.total > 0 && (
                <div className="history-stats">
                  <div className="stat-card">
                    <span className="stat-value">{queueStats.total}</span>
                    <span className="stat-label">总任务数</span>
                  </div>
                  <div className="stat-card">
                    <span className="stat-value">{queueStats.pending}</span>
                    <span className="stat-label">等待中</span>
                  </div>
                  <div className="stat-card">
                    <span className="stat-value">{queueStats.uploading}</span>
                    <span className="stat-label">上传中</span>
                  </div>
                  <div className="stat-card">
                    <span className="stat-value">{formatFileSize(queueStats.allBytes)}</span>
                    <span className="stat-label">队列总大小</span>
                  </div>
                  <div className="stat-card">
                    <span className="stat-value">{formatFileSize(queueStats.pendingBytes)}</span>
                    <span className="stat-label">待上传大小</span>
                  </div>
                </div>
              )}
            </div>

            <div className="queue-list">
              {queue.length === 0 ? (
                <div className="empty-state">
                  <p>队列为空</p>
                  <p>当前目标目录：{alistPath}</p>
                  <p>先选择目标目录，再拖拽文件或点击"选择文件"添加</p>
                </div>
              ) : (
                <table>
                  <thead>
                    <tr>
                      <th><input type="checkbox" checked={allFilteredSelected} onChange={toggleSelectAll} /></th>
                      <th>文件名</th>
                      <th>大小</th>
                      <th>目标路径</th>
                      <th>状态</th>
                      <th>重试次数</th>
                      <th>添加时间</th>
                      <th>操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {pagedQueue.map(task => (
                      <Fragment key={task.id}>
                      <tr
                        onContextMenu={(e) => {
                          if (task.status !== 'pending') return;
                          e.preventDefault();
                          e.stopPropagation();
                          setQueueMenu({ x: e.clientX, y: e.clientY, taskId: task.id });
                        }}
                      >
                        <td><input type="checkbox" checked={selectedTaskIds.has(task.id)} onChange={() => toggleSelect(task.id)} /></td>
                        <td>
                          <button
                            type="button"
                            className={`task-name-toggle ${expandedTaskId === task.id ? 'expanded' : ''}`}
                            onClick={() => setExpandedTaskId(expandedTaskId === task.id ? null : task.id)}
                            aria-expanded={expandedTaskId === task.id}
                          >
                            <span className="task-expand-icon" aria-hidden="true">▶</span>
                            <span className="task-file-name">{task.file.name}</span>
                          </button>
                        </td>
                        <td>{formatFileSize(task.file.size)}</td>
                        <td>
                          <span>{task.alist_path}</span>
                          {task.file.size > FOUR_GB && (
                            <span className="large-file-badge" title="该文件超过 4GB。大文件上传耗时较长，若 1 小时内未完成可能因 Token 过期导致失败。建议在上传带宽较好时上传，或先压缩/分卷处理。">
                              大文件风险
                            </span>
                          )}
                        </td>
                        <td>
                          <span className={`status-badge status-${task.status}`}>
                            {task.status === 'pending' && '等待中'}
                            {task.status === 'uploading' && `上传中 ${formatTaskProgress(task.progress)}%`}
                            {task.status === 'completed' && '已完成'}
                            {task.status === 'failed' && '失败'}
                            {task.status === 'cancelled' && '已取消'}
                          </span>
                        </td>
                        <td>{task.retry_count}</td>
                        <td>{formatDateTime(task.created_at)}</td>
                        <td>
                          {task.status === 'failed' && (
                            <button 
                              onClick={() => retryUpload(task.id)}
                              className="small"
                            >
                              重试
                            </button>
                          )}
                         <button 
                           onClick={() => removeFromQueue(task.id)}
                           className="small danger"
                         >
                           删除
                         </button>
                         <button
                           onClick={() => handleOpenFileLocation(task.file.path)}
                           className="small"
                           title="打开文件所在目录"
                         >
                           定位
                         </button>
                       </td>
                     </tr>
                      {expandedTaskId === task.id && (
                        <tr className="task-detail-row">
                          <td colSpan={8}>
                            <div className="task-path-detail">
                              <div>
                                <span className="task-path-label">本地路径</span>
                                <code title={task.file.path}>{task.file.path}</code>
                              </div>
                              <div>
                                <span className="task-path-label">OpenList 目标</span>
                                <code>{task.alist_path}</code>
                              </div>
                              <div>
                                <span className="task-path-label">添加时间</span>
                                <code>{formatDateTime(task.created_at)}</code>
                              </div>
                            </div>
                          </td>
                        </tr>
                      )}
                      </Fragment>
                    ))}
                  </tbody>
                 </table>
               )}
               {queueTotalPages > 1 && (
                 <div className="history-pagination">
                   <button
                     type="button"
                     disabled={queueCurrentPage <= 1}
                     onClick={() => setQueueCurrentPage(p => Math.max(1, p - 1))}
                   >
                     上一页
                   </button>
                   <span className="pagination-info">
                     第 {queueCurrentPage} / {queueTotalPages} 页（共 {filteredQueue.length} 条）
                   </span>
                   <button
                     type="button"
                     disabled={queueCurrentPage >= queueTotalPages}
                     onClick={() => setQueueCurrentPage(p => Math.min(queueTotalPages, p + 1))}
                   >
                     下一页
                   </button>
                 </div>
               )}
             </div>
          </div>
        )}

        {activeTab === 'history' && (
          <div className="history-tab">
            <div className="history-toolbar">
              <div className="history-filter">
                <button
                  type="button"
                  className={historyFilter === 'all' ? 'active' : ''}
                  onClick={() => { setHistoryFilter('all'); fetchHistoryPage(1, 'all', historySearchText, historySortOrder); }}
                >
                  全部 ({historyPage?.total ?? 0})
                </button>
                <button
                  type="button"
                  className={historyFilter === 'completed' ? 'active' : ''}
                  onClick={() => { setHistoryFilter('completed'); fetchHistoryPage(1, 'completed', historySearchText, historySortOrder); }}
                >
                  成功 ({historyPage?.stats?.completed ?? 0})
                </button>
                <button
                  type="button"
                  className={historyFilter === 'failed' ? 'active' : ''}
                  onClick={() => { setHistoryFilter('failed'); fetchHistoryPage(1, 'failed', historySearchText, historySortOrder); }}
                >
                  失败 ({historyPage?.stats?.failed ?? 0})
                </button>
              </div>
              <div className="history-search-wrapper">
                <input
                  type="text"
                  placeholder="搜索文件名..."
                  value={historySearchText}
                  onChange={(e) => setHistorySearchText(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') { fetchHistoryPage(1, historyFilter, historySearchText, historySortOrder); }
                    if (e.key === 'Escape' && historySearchText) {
                      e.preventDefault();
                      setHistorySearchText('');
                      fetchHistoryPage(1, historyFilter, '', historySortOrder);
                    }
                  }}
                  className="history-search-input"
                />
                {historySearchText && (
                  <button
                    type="button"
                    className="history-search-clear"
                    onClick={() => { setHistorySearchText(''); fetchHistoryPage(1, historyFilter, '', historySortOrder); }}
                    title="清空搜索内容"
                    aria-label="清空搜索内容"
                  >
                    ✕
                  </button>
                )}
              </div>
              <button
                type="button"
                onClick={handleRequeueSelectedFailed}
                disabled={historySelectedIds.size === 0}
                title="只把这些勾选的失败记录重新加入待上传队列"
              >
                重试选中 ({historySelectedIds.size})
              </button>
              <button
                type="button"
                onClick={handleRequeueAllFailed}
                disabled={!historyPage?.stats?.failed}
                title="把本地文件仍存在的失败记录批量重新加入待上传队列（磁盘已接回后使用）"
              >
                重试全部失败 ({historyPage?.stats?.failed ?? 0})
              </button>
              <button type="button" onClick={handleClearHistory} disabled={history.length === 0}>
                清空历史
              </button>
            </div>

            {historyPage && historyPage.total > 0 && (
              <div className="history-stats">
                <div className="stat-card">
                  <span className="stat-value">{historyStats.todayCount}</span>
                  <span className="stat-label">今日上传数</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{formatFileSize(historyStats.todayBytes)}</span>
                  <span className="stat-label">今日上传量</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{historyStats.total}</span>
                  <span className="stat-label">总上传数</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{historyStats.successRate}%</span>
                  <span className="stat-label">成功率</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{formatFileSize(historyStats.totalBytes)}</span>
                  <span className="stat-label">总上传量</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{formatFileSize(historyStats.monthBytes)}</span>
                  <span className="stat-label">本月上传量</span>
                </div>
                <div className="stat-card">
                  <span className="stat-value">{formatSpeed(historyStats.avgSpeed)}</span>
                  <span className="stat-label">平均速度</span>
                </div>
              </div>
            )}

            <div className="history-list">
              {history.length === 0 ? (
                <div className="empty-state">
                  <p>{(historyPage?.total ?? 0) === 0 ? '暂无历史记录' : '当前筛选下暂无历史记录'}</p>
                </div>
              ) : (
                <table>
                  <thead>
                    <tr>
                      <th style={{ width: 36 }}>
                        <input
                          type="checkbox"
                          checked={allSelectableHistorySelected}
                          onChange={toggleHistorySelectAll}
                          disabled={selectableHistoryIds.length === 0}
                          title="全选本页失败记录"
                        />
                      </th>
                      <th>文件名</th>
                      <th>大小</th>
                      <th>目标路径</th>
                      <th>状态</th>
                      <th
                        onClick={() => {
                          const next = historySortOrder === 'desc' ? 'asc' : 'desc';
                          setHistorySortOrder(next);
                          fetchHistoryPage(historyCurrentPage, historyFilter, historySearchText, next);
                        }}
                        style={{ cursor: 'pointer', userSelect: 'none' }}
                        title="点击切换排序"
                      >
                        完成时间 {historySortOrder === 'desc' ? '▼' : '▲'}
                      </th>
                      <th>耗时</th>
                      <th>操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {history.map(task => (
                      <Fragment key={task.id}>
                        <tr
                          onClick={() => setExpandedHistoryTaskId(expandedHistoryTaskId === task.id ? null : task.id)}
                          style={{ cursor: 'pointer' }}
                          className={task.resolved ? 'blocked-row-resolved' : ''}
                        >
                          <td onClick={(e) => e.stopPropagation()}>
                            <input
                              type="checkbox"
                              checked={historySelectedIds.has(task.id)}
                              onChange={() => toggleHistorySelect(task.id)}
                              disabled={!(task.status === 'failed' && !task.resolved)}
                            />
                          </td>
                          <td><span className="task-file-name" title={task.file.name}>{task.file.name}</span></td>
                          <td>{formatFileSize(task.file.size)}</td>
                          <td>{task.alist_path}</td>
                          <td>
                            <span className={`status-badge status-${task.status} ${task.error ? 'with-error' : ''}`}>
                              {task.status === 'completed' ? '成功' : '失败'}
                              {task.error && `: ${task.error}`}
                            </span>
                            {isTaskRequeued(task) && (
                              <span className="status-badge status-pending" title="该失败记录已重新加入待上传队列，上传完成后此记录会被自动替换">
                                已在队列
                              </span>
                            )}
                            {task.resolved && (
                              <span className="status-badge status-completed" title="已手动处理（如通过网页等其他方式补传成功）">
                                已处理
                              </span>
                            )}
                          </td>
                          <td>{formatDateTime(task.end_time)}</td>
                          <td>{task.duration ? formatDuration(task.duration) : '-'}</td>
                          <td onClick={(e) => e.stopPropagation()}>
                            {task.status === 'failed' && !task.resolved && (
                              <button
                                type="button"
                                onClick={() => handleHistoryRetry(task)}
                                className={`small ${historyRetryStatus[task.id] === 'queued' ? 'queued' : ''}`}
                                disabled={isTaskRequeued(task) || historyRetryStatus[task.id] === 'queued'}
                                title={isTaskRequeued(task) ? '已重新加入待上传队列' : undefined}
                              >
                                {isTaskRequeued(task) ? '已在队列' : historyRetryStatus[task.id] === 'queued' ? '已加入队列' : '重试'}
                              </button>
                            )}
                            {task.status === 'failed' && !task.resolved && (
                              <button
                                type="button"
                                onClick={() => handleHistoryResolve(task)}
                                className="small"
                                title="已通过其他方式（如网页上传）补传成功，不再需要重试"
                              >
                                标记已处理
                              </button>
                            )}
                            <button
                              type="button"
                              onClick={() => handleOpenFileLocation(task.file.path)}
                              className="small"
                              title="打开文件所在目录"
                            >
                              定位
                            </button>
                          </td>
                        </tr>
                        {expandedHistoryTaskId === task.id && (
                          <tr className="task-detail-row">
                          <td colSpan={8}>
                              <div className="task-path-detail">
                                <div>
                                  <span className="task-path-label">本地路径</span>
                                  <code title={task.file.path}>{task.file.path}</code>
                                </div>
                                <div>
                                  <span className="task-path-label">OpenList 目标</span>
                                  <code>{task.alist_path}</code>
                                </div>
                                {task.api_response && (
                                  <div>
                                    <span className="task-path-label">接口返回值</span>
                                    <code className="api-response-detail">{task.api_response}</code>
                                  </div>
                                )}
                              </div>
                            </td>
                          </tr>
                        )}
                      </Fragment>
                    ))}
                  </tbody>
                </table>
              )}
              {historyPage && historyPage.total_pages > 1 && (
                <div className="history-pagination">
                  <button
                    type="button"
                    disabled={historyCurrentPage <= 1}
                    onClick={() => fetchHistoryPage(historyCurrentPage - 1, historyFilter, historySearchText, historySortOrder)}
                  >
                    上一页
                  </button>
                  <span className="pagination-info">
                    第 {historyCurrentPage} / {historyPage.total_pages} 页（共 {historyPage.total} 条）
                  </span>
                  <button
                    type="button"
                    disabled={historyCurrentPage >= historyPage.total_pages}
                    onClick={() => fetchHistoryPage(historyCurrentPage + 1, historyFilter, historySearchText, historySortOrder)}
                  >
                    下一页
                  </button>
                </div>
              )}
            </div>
          </div>
        )}

        {activeTab === 'blocked' && (
          <div className="blocked-tab">
            <div className="tab-header">
              <h2>被拦截文件记录</h2>
              <span className="field-hint">
                待处理 {blockedStats.unresolved} 条 · 可重新入队 {blockedStats.requeueReady} 条 · 仍需处理 {blockedStats.stillBlocked} 条{blockedStats.missing > 0 ? ` · 本地缺失 ${blockedStats.missing} 条` : ''}
              </span>
              <div className="history-search-wrapper">
                <input
                  type="text"
                  placeholder="搜索文件名或路径..."
                  value={blockedSearchText}
                  onChange={(e) => setBlockedSearchText(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Escape' && blockedSearchText) {
                      e.preventDefault();
                      setBlockedSearchText('');
                    }
                  }}
                  className="history-search-input"
                />
                {blockedSearchText && (
                  <button
                    type="button"
                    className="history-search-clear"
                    onClick={() => setBlockedSearchText('')}
                    title="清空搜索内容"
                  >
                    ✕
                  </button>
                )}
              </div>
              <button onClick={clearBlockedFiles} className="danger" disabled={blockedFiles.length === 0}>
                清空所有记录
              </button>
            </div>
            {filteredBlockedFiles.length === 0 ? (
              <p>{blockedFiles.length === 0 ? '暂无被拦截文件记录' : '当前筛选下暂无记录'}</p>
            ) : (
              <table>
                <thead>
                  <tr>
                    <th>文件名</th>
                    <th>文件大小</th>
                    <th>原因</th>
                    <th
                      onClick={() => setBlockedSortOrder(prev => prev === 'desc' ? 'asc' : 'desc')}
                      style={{ cursor: 'pointer', userSelect: 'none' }}
                      title="点击切换排序"
                    >
                      时间 {blockedSortOrder === 'desc' ? '▼' : '▲'}
                    </th>
                    <th>状态</th>
                    <th>操作</th>
                  </tr>
                </thead>
                <tbody>
                  {filteredBlockedFiles.map((record) => {
                    const realIndex = blockedFiles.indexOf(record);
                    const savedReasons = record.reasons ?? [];
                    const liveReasons = record.current_reasons ?? savedReasons;
                    const actionReasons = record.resolved ? savedReasons : liveReasons;
                    const reasonText = !record.resolved && record.current_reasons
                      ? (record.current_reasons.length > 0
                        ? record.current_reasons.map(reason => formatBlockedReason(reason, record.file_name)).join('\n')
                        : '按当前限制校验已不再构成拦截，可重新入队')
                      : record.reason;
                    const stillBlocked = record.resolved || record.still_blocked !== false;
                    const alreadyQueued = !record.resolved && isBlockedTaskQueued(record);
                    const canRequeue = !record.resolved && !stillBlocked && !alreadyQueued;
                    const hasNameReason = actionReasons.length > 0
                      ? actionReasons.some((reason: BlockedReason) => reason.kind === 'name_too_long')
                      : record.reason.includes('文件名过长') || record.reason.includes('目录名过长');
                    const hasSizeReason = actionReasons.length > 0
                      ? actionReasons.some((reason: BlockedReason) => reason.kind === 'file_too_large')
                      : record.file_size > FIVE_GB;
                    const hasTargetPathReason = actionReasons.some((reason: BlockedReason) => reason.kind === 'target_path_too_long')
                      || (actionReasons.length === 0 && record.reason.includes('目标目录名过长'));
                    const isDirectory = record.is_directory ?? (record.file_size === 0 && record.file_name.endsWith('-dir'));
                    const canSplit = !canRequeue && hasSizeReason && !hasTargetPathReason && !isDirectory;
                    const canRename = !canRequeue && (hasNameReason || (isDirectory && hasTargetPathReason)) && !hasSizeReason;
                    return (
                    <Fragment key={realIndex}>
                    <tr className={record.resolved ? 'blocked-row-resolved' : ''}>
                      <td>
                        <button
                          type="button"
                          className={`task-name-toggle ${expandedBlockedIndex === realIndex ? 'expanded' : ''}`}
                          onClick={() => setExpandedBlockedIndex(expandedBlockedIndex === realIndex ? null : realIndex)}
                          aria-expanded={expandedBlockedIndex === realIndex}
                        >
                          <span className="task-expand-icon" aria-hidden="true">▶</span>
                          <span className="task-file-name">{record.file_name}</span>
                        </button>
                      </td>
                      <td>{formatFileSize(record.file_size)}</td>
                      <td title={reasonText}>
                        {reasonText.split('\n').map((line, lineIndex) => (
                          <div key={lineIndex}>{line}</div>
                        ))}
                      </td>
                      <td>{new Date(record.blocked_at).toLocaleString()}</td>
                      <td>
                        {record.resolved ? (
                          <span className="status-badge status-completed">已处理</span>
                        ) : alreadyQueued ? (
                          <span className="status-badge status-completed">已在队列中</span>
                        ) : canRequeue ? (
                          <span className="status-badge status-completed">误拦截已解除</span>
                        ) : (
                          <span className="status-badge status-pending">待处理</span>
                        )}
                      </td>
                      <td>
                        {!record.resolved && canSplit && (
                          <button
                            onClick={() => handleSplitCompress(record, realIndex)}
                            className="small primary"
                            disabled={!!compressStates[record.file_path]}
                            title={hasNameReason
                              ? '名称和大小均超限，分卷压缩将同时处理两个问题'
                              : '自动分卷压缩并加入上传队列'}
                          >
                            {compressStates[record.file_path]?.kind === 'compress'
                              ? (compressStates[record.file_path].phase === 'queued' ? '排队中...' : `压缩中 ${compressStates[record.file_path].percent}%`)
                              : '分卷压缩'}
                          </button>
                        )}
                        {!record.resolved && canRename && (
                          <button
                            onClick={() => handleRenameAndUpload(record, realIndex)}
                            className="small primary"
                            disabled={!!compressStates[record.file_path]}
                            title="自动截断名称至限制内（目录名 175 字节 / 文件名 383 字节）后加入上传队列"
                          >
                            {compressStates[record.file_path]?.kind === 'rename' ? '处理中...' : '改名重传'}
                          </button>
                        )}
                        {canRequeue && (
                          <button
                            onClick={() => handleRequeueBlockedFile(record)}
                            className="small primary"
                            disabled={!!compressStates[record.file_path] || record.file_exists === false || !record.target_path}
                            title={record.file_exists === false
                              ? '本地文件不存在，无法重新入队'
                              : !record.target_path
                                ? '拦截记录缺少 OpenList 目标路径，无法重新入队'
                                : '按当前限制已不再构成拦截，直接加入上传队列'}
                          >
                            {compressStates[record.file_path]?.kind === 'requeue' ? '入队中...' : '重新入队'}
                          </button>
                        )}
                        {!record.resolved && (
                          <button
                            onClick={() => resolveBlockedFile(realIndex)}
                            className="small"
                            title="已将该文件分卷压缩并重新上传"
                          >
                            标记已处理
                          </button>
                        )}
                        <button onClick={() => removeBlockedFile(realIndex)} className="small danger">
                          删除
                        </button>
                        <button
                          onClick={() => handleOpenFileLocation(record.file_path)}
                          className="small"
                          title="打开文件所在目录"
                        >
                          定位
                        </button>
                      </td>
                    </tr>
                    {expandedBlockedIndex === realIndex && (
                      <tr className="task-detail-row">
                        <td colSpan={6}>
                          <div className="task-path-detail">
                            <div>
                              <span className="task-path-label">本地路径</span>
                              <code title={record.file_path}>{record.file_path}</code>
                            </div>
                            <div>
                              <span className="task-path-label">OpenList 目标</span>
                              <code>{record.target_path || '-'}</code>
                            </div>
                          </div>
                        </td>
                      </tr>
                    )}
                    </Fragment>
                    );
                  })}
                </tbody>
              </table>
            )}
          </div>
        )}

        {activeTab === 'cleanup' && (
          <div className="cleanup-tab">
            <div className="tab-header">
              <h2>已上传待清理</h2>
              <button onClick={handleCleanupAll} className="danger" disabled={cleanupRecords.length === 0}>
                全部移入回收站
              </button>
            </div>
            <p className="field-hint">
              以下文件夹/文件已全部上传成功，本地数据可以删除。移入回收站后可在回收站中恢复；超过回收站容量的项目将被直接删除，不会进入回收站。
            </p>
            {cleanupRecords.length === 0 ? (
              <p>暂无待清理项目（文件夹批次全部上传成功后会出现在这里）</p>
            ) : (
              <table>
                <thead>
                  <tr>
                    <th>名称</th>
                    <th>类型</th>
                    <th>文件数</th>
                    <th>总大小</th>
                    <th>完成时间</th>
                    <th>状态</th>
                    <th>操作</th>
                  </tr>
                </thead>
                <tbody>
                  {cleanupRecords.map((record) => (
                    <tr key={record.id}>
                      <td title={record.path}>{record.name}</td>
                      <td>{record.is_directory ? '文件夹' : '文件'}</td>
                      <td>{record.file_count}</td>
                      <td>{formatFileSize(record.total_size)}</td>
                      <td>{new Date(record.completed_at).toLocaleString()}</td>
                      <td>
                        {record.marked ? (
                          <span className="status-badge status-completed">已标记 delete-</span>
                        ) : (
                          <span className="status-badge status-pending">未标记</span>
                        )}
                      </td>
                      <td>
                        {!record.marked && (
                          <button
                            onClick={() => handleRetryMarkCleanup(record)}
                            className="small primary"
                            title="为该项加 delete- 前缀"
                          >
                            标记
                          </button>
                        )}
                        <button
                          onClick={() => handleOpenFileLocation(record.path)}
                          className="small"
                        >
                          打开位置
                        </button>
                        <button
                          onClick={() => handleCleanupOne(record)}
                          className="small danger"
                        >
                          移入回收站
                        </button>
                        <button
                          onClick={() => dismissCleanupItem(record.id)}
                          className="small"
                          title="不再显示此项（不影响本地文件）"
                        >
                          忽略
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>
        )}

        {activeTab === 'settings' && (
          <div className="settings-tab">
            <div className="settings-section">
              <h3>OpenList 账号配置</h3>
              <div className="form-group">
                <label>服务地址:</label>
                <input
                  type="text"
                  value={configForm.alist.base_url}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, base_url: e.target.value }
                  })}
                  placeholder="http://127.0.0.1:5244"
                />
              </div>
              <div className="form-group">
                <label>用户名:</label>
                <input
                  type="text"
                  value={configForm.alist.username}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, username: e.target.value }
                  })}
                  placeholder="填写你的 OpenList 账号"
                />
              </div>
              <div className="form-group">
                <label>密码:</label>
                <div className="password-input-wrapper">
                  <input
                    type={showPassword ? "text" : "password"}
                    value={configForm.alist.password}
                    onChange={(e) => setConfigForm({
                      ...configForm,
                      alist: { ...configForm.alist, password: e.target.value }
                    })}
                    placeholder="填写你的 OpenList 密码"
                  />
                  <button
                    type="button"
                    className="password-toggle"
                    onClick={() => setShowPassword(!showPassword)}
                    aria-label={showPassword ? '隐藏密码' : '显示密码'}
                  >
                    <span className={`eye-icon ${showPassword ? 'visible' : ''}`} />
                  </button>
                </div>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="autoLogin"
                  checked={configForm.alist.auto_login}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, auto_login: e.target.checked }
                  })}
                />
                <label htmlFor="autoLogin">启动时自动登录</label>
              </div>
              <div className="form-group">
                <label>OpenList 路径:</label>
                <input
                  type="text"
                  value={configForm.alist.exe_path}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, exe_path: e.target.value }
                  })}
                  placeholder="C:\\openlist\\openlist.exe（留空则不自动启动）"
                />
              </div>
              <div className="form-group">
                <button
                  onClick={async () => {
                    if (testingAlist) return;
                    setTestingAlist(true);
                    await writeClientLog('点击测试启动 OpenList');
                    try {
                      // 先保存配置，确保 exe_path 已持久化
                      await saveConfig(normalizeAppConfig(configForm));
                      const result = await invoke<string>('test_start_alist');
                      await writeClientLog(`测试启动 OpenList 结果: ${result}`);
                      window.alert(result);
                      // 如果启动成功，触发加速健康检测
                      if (result.includes('已就绪') || result.includes('已在运行')) {
                        useAppStore.getState().fastCheckHealth();
                      }
                    } catch (error) {
                      const message = error instanceof Error ? error.message : String(error);
                      await writeClientLog(`测试启动 OpenList 失败: ${message}`);
                      window.alert(`启动失败: ${message}`);
                    } finally {
                      setTestingAlist(false);
                    }
                  }}
                  className="secondary small"
                  disabled={!configForm.alist.exe_path || testingAlist}
                >
                  {testingAlist ? '正在启动...' : '测试启动 OpenList'}
                </button>
                <span className="field-hint">点击前会自动保存配置；启动后等待最多 30 秒检测就绪</span>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="killAlistOnExit"
                  checked={configForm.alist.kill_on_exit}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, kill_on_exit: e.target.checked }
                  })}
                />
                <label htmlFor="killAlistOnExit">退出时关闭 OpenList</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="runInBackground"
                  checked={configForm.alist.run_in_background}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, run_in_background: e.target.checked }
                  })}
                />
                <label htmlFor="runInBackground">后台启动 OpenList（隐藏控制台窗口）</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="useSystemProxy"
                  checked={configForm.alist.use_system_proxy}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    alist: { ...configForm.alist, use_system_proxy: e.target.checked }
                  })}
                />
                <label htmlFor="useSystemProxy">使用系统代理（远程 OpenList 才需要，本地默认关闭）</label>
              </div>
              <div className="toolbar-actions">
                <button 
                  onClick={async () => {
                    await writeClientLog(`点击登录获取 Token: base_url=${configForm.alist.base_url}, username=${configForm.alist.username}, password_length=${configForm.alist.password.length}`);

                    try {
                      await useAppStore.getState().login(
                        configForm.alist.base_url,
                        configForm.alist.username,
                        configForm.alist.password
                      );
                      setConnectionStatus('success');
                      setConnectionMessage('登录成功，Token 已保存');
                      await writeClientLog('登录获取 Token 成功');
                      setTimeout(() => setConnectionStatus('idle'), 5000);
                    } catch (error) {
                      const message = error instanceof Error ? error.message : String(error);
                      setConnectionStatus('error');
                      setConnectionMessage(message);
                      await writeClientLog(`登录获取 Token 失败: ${message}`);
                      setTimeout(() => setConnectionStatus('idle'), 5000);
                    }
                  }} 
                  className="secondary"
                  disabled={!configForm.alist.username || !configForm.alist.password}
                >
                  登录获取 Token
                </button>
                <button onClick={handleTestConnection} className="secondary">
                  测试连接
                </button>
              </div>
              {connectionStatus === 'success' && (
                <span className="test-result success">
                  {connectionMessage || (configForm.alist.token ? 'Token 已缓存' : '连接成功')}
                </span>
              )}
              {connectionStatus === 'error' && (
                <span className="test-result error">{connectionMessage || '认证失败，请检查账号密码'}</span>
              )}
              {configForm.alist.token && (
                <div className="token-info">
                  <span className="token-label">Token（自动缓存，无需修改）:</span>
                  <code>{configForm.alist.token.substring(0, 20)}...</code>
                </div>
              )}
            </div>

            <div className="settings-section">
              <h3>上传配置</h3>
              <div className="form-group">
                <label>并发数:</label>
                <input
                  type="number"
                  min="1"
                  max="10"
                  value={configForm.upload.concurrency}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, concurrency: parseInt(e.target.value) || 1 }
                  })}
                />
              </div>
              <div className="form-group">
                <label>最大重试次数:</label>
                <input
                  type="number"
                  min="0"
                  max="10"
                  value={configForm.upload.max_retries}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, max_retries: parseInt(e.target.value) || 0 }
                  })}
                />
              </div>
              <div className="form-group">
                <label>每轮最大上传任务数:</label>
                <input
                  type="number"
                  min="0"
                  value={configForm.upload.max_tasks_per_run}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, max_tasks_per_run: parseInt(e.target.value) || 0 }
                  })}
                />
                <span className="field-hint">0 表示不限，达到数量后本轮自动停止</span>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="refreshIndexAfterUpload"
                  checked={configForm.upload.refresh_index_after_upload}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, refresh_index_after_upload: e.target.checked }
                  })}
                />
                <label htmlFor="refreshIndexAfterUpload">上传成功后刷新目标目录触发索引更新</label>
              </div>
              <div className="form-group">
                <label>上传限速 MB/s:</label>
                <div className="speed-limit-control">
                  <select
                    value={speedLimitCustomMode ? -1 : (() => {
                      const mb_s = speedLimitToMBs(configForm.upload.speed_limit);
                      const presets = [0, 1, 2, 5, 10];
                      return presets.includes(mb_s) ? mb_s : -1;
                    })()}
                    onChange={(e) => {
                      const val = parseFloat(e.target.value);
                      if (val === -1) {
                        if (!speedLimitCustomMode) {
                          const mb_s = speedLimitToMBs(configForm.upload.speed_limit);
                          setSpeedLimitCustomText(mb_s === 0 ? '' : String(mb_s));
                        }
                        setSpeedLimitCustomMode(true);
                        return;
                      }
                      setSpeedLimitCustomMode(false);
                      setSpeedLimitCustomText('');
                      const bytesPerSec = val === 0 ? 0 : Math.round(val * 1000000);
                      setConfigForm({ ...configForm, upload: { ...configForm.upload, speed_limit: bytesPerSec } });
                    }}
                  >
                    <option value={0}>不限速</option>
                    <option value={1}>1 MB/s</option>
                    <option value={2}>2 MB/s</option>
                    <option value={5}>5 MB/s</option>
                    <option value={10}>10 MB/s</option>
                    <option value={-1}>自定义</option>
                  </select>
                  {speedLimitCustomMode && (
                    <input
                      type="number"
                      min="0"
                      max="1000"
                      step="0.1"
                      value={speedLimitCustomText}
                      onChange={(e) => {
                        setSpeedLimitCustomText(e.target.value);
                        const v = parseFloat(e.target.value);
                        const bytesPerSec = Number.isFinite(v) && v > 0 ? Math.round(v * 1000000) : 0;
                        setConfigForm({ ...configForm, upload: { ...configForm.upload, speed_limit: bytesPerSec } });
                      }}
                    />
                  )}
                </div>
                <span className="field-hint">通过 OpenList API 控制 OpenList → 云盘的上传速度，0 表示不限速</span>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="asTask"
                  checked={configForm.upload.as_task}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, as_task: e.target.checked }
                  })}
                />
                <label htmlFor="asTask">使用 OpenList 后台任务模式</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="showProgress"
                  checked={configForm.upload.show_progress}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, show_progress: e.target.checked }
                  })}
                />
<label htmlFor="showProgress">显示上传进度</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="refreshIndexAfterUpload"
                  checked={configForm.upload.refresh_index_after_upload ?? true}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, refresh_index_after_upload: e.target.checked }
                  })}
                />
                <label htmlFor="refreshIndexAfterUpload">上传成功后刷新目录索引（OpenList 增量索引，便于搜索新文件）</label>
              </div>
              <div className="form-group">
                <label>WinRAR (rar.exe) 路径:</label>
                <input
                  type="text"
                  value={configForm.upload.rar_path || ''}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, rar_path: e.target.value }
                  })}
                  placeholder="C:\Program Files\WinRAR\rar.exe"
                />
                <span className="field-hint">用于被拦截的大文件分卷压缩</span>
              </div>
              <div className="form-group">
                <label>分卷大小 (MB):</label>
                <input
                  type="number"
                  min="100"
                  max="10240"
                  value={configForm.upload.split_volume_mb ?? 2000}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, split_volume_mb: parseInt(e.target.value) || 2000 }
                  })}
                />
                <span className="field-hint">每卷大小，默认 2000MB（115 网盘非会员单文件限制 5GB）</span>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="blockDuplicateFileUpload"
                  checked={configForm.upload.block_duplicate_file_upload}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, block_duplicate_file_upload: e.target.checked }
                  })}
                />
                <label htmlFor="blockDuplicateFileUpload">拦截同一文件重复添加（不同目标路径也拦截）</label>
              </div>

              <div className="checkbox-group">
                <input
                  type="checkbox"
                  id="deleteSourceAfterCompress"
                  checked={configForm.upload.delete_source_after_compress}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, delete_source_after_compress: e.target.checked }
                  })}
                />
                <label htmlFor="deleteSourceAfterCompress">分卷压缩成功后删除原文件</label>
              </div>

              <div className="checkbox-group">
                <input
                  type="checkbox"
                  id="markUploadedDeletePrefix"
                  checked={configForm.upload.mark_uploaded_delete_prefix ?? true}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, mark_uploaded_delete_prefix: e.target.checked }
                  })}
                />
                <label htmlFor="markUploadedDeletePrefix">上传完成后本地加 delete- 前缀（标记可删除）</label>
                <span className="field-hint">文件夹批次全部上传成功后将本地文件夹改名为 delete-开头，单文件上传成功后同样改名文件名；文件夹内部文件不改名。路径过长或被占用时跳过并记录日志</span>
              </div>

              <div className="form-group">
                <label>同名文件策略:</label>
                <select
                  value={configForm.upload.file_exists_strategy?.strategy || 'skip'}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, file_exists_strategy: { strategy: e.target.value } }
                  })}
                >
                  <option value="skip">跳过（同名不覆盖，秒完成）</option>
                  <option value="overwrite">覆盖（SHA1秒传+不同内容覆盖）</option>
                </select>
                <span className="field-hint">覆盖模式上传前计算全文件SHA1，相同内容秒传不实际传数据，不同内容覆盖旧文件</span>
              </div>

              <div className="form-group">
                <label>上传失败后行为:</label>
                <select
                  value={configForm.upload.fail_action || 'stop'}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, fail_action: e.target.value }
                  })}
                >
                  <option value="stop">停止整个队列（默认）</option>
                  <option value="skip">跳过失败文件，继续上传</option>
                </select>
              </div>

              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="notifyOnComplete"
                  checked={configForm.upload.notify_on_complete}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, notify_on_complete: e.target.checked }
                  })}
                />
                <label htmlFor="notifyOnComplete">上传完成后发送系统通知</label>
              </div>

              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="minimizeOnClose"
                  checked={configForm.upload.minimize_on_close}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, minimize_on_close: e.target.checked }
                  })}
                />
                <label htmlFor="minimizeOnClose">关闭窗口时最小化到托盘，不退出程序</label>
              </div>

              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="blockFilesOver5gb"
                  checked={configForm.upload.block_files_over_5gb}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, block_files_over_5gb: e.target.checked }
                  })}
                />
                <label htmlFor="blockFilesOver5gb">拦截超过 5GB 的单个文件（适用于 115 网盘非会员限制）</label>
              </div>

              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="warnFilesOver4gb"
                  checked={configForm.upload.warn_files_over_4gb}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, warn_files_over_4gb: e.target.checked }
                  })}
                />
                <label htmlFor="warnFilesOver4gb">对超过 4GB 的文件显示上传失败风险提示</label>
              </div>

              <div className="large-file-notice">
                115 网盘非会员单个文件最大支持 5GB；超过 4GB 的文件上传耗时较长，若 1 小时内未完成可能因 Token 过期导致失败。
              </div>
              
              <div className="form-group radio-group">
                <label>上传方式:</label>
                <div className="radio-options">
                  <label className="radio-label">
                    <input
                      type="radio"
                      name="uploadMethod"
                      value="stream"
                      checked={configForm.upload.upload_method === 'stream'}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { ...configForm.upload, upload_method: e.target.value }
                      })}
                    />
                    Stream（流式上传）
                  </label>
                  <label className="radio-label">
                    <input
                      type="radio"
                      name="uploadMethod"
                      value="form"
                      checked={configForm.upload.upload_method === 'form'}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { ...configForm.upload, upload_method: e.target.value }
                      })}
                    />
                    Form（表单上传）
                  </label>
                </div>
              </div>
              
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="enableNotification"
                  checked={configForm.upload.notification?.enabled || false}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { 
                      ...configForm.upload, 
                      notification: {
                        enabled: e.target.checked,
                        webhook_url: configForm.upload.notification?.webhook_url || "",
                        channels: configForm.upload.notification?.channels || ["feishu"],
                      }
                    }
                  })}
                />
                <label htmlFor="enableNotification">启用失败通知</label>
              </div>
              
              {(configForm.upload.notification?.enabled || false) && (
                <div className="notification-settings">
                  <div className="form-group">
                    <label>Webhook URL:</label>
                    <input
                      type="text"
                      placeholder="https://open.feishu.cn/open-apis/bot/v2/hook/..."
                      value={configForm.upload.notification?.webhook_url || ""}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { 
                          ...configForm.upload, 
                          notification: {
                            enabled: configForm.upload.notification?.enabled || false,
                            webhook_url: e.target.value,
                            channels: configForm.upload.notification?.channels || ["feishu"],
                          }
                        }
                      })}
                    />
                  </div>
                 <div className="notification-notice">
                   ℹ️ 当文件上传失败超过重试阈值时，将发送通知并停止队列
                 </div>
                 <div className="form-group checkbox-group">
                   <input
                     type="checkbox"
                     id="notifyFeishuOnQueueComplete"
                     checked={configForm.upload.notify_feishu_on_queue_complete || false}
                     onChange={(e) => setConfigForm({
                       ...configForm,
                       upload: {
                         ...configForm.upload,
                         notify_feishu_on_queue_complete: e.target.checked
                       }
                     })}
                   />
                   <label htmlFor="notifyFeishuOnQueueComplete">队列上传完成后发送飞书通知</label>
                 </div>
                 <div className="settings-actions">
                    <button onClick={handleTestNotification} className="secondary small">
                      发送测试通知
                    </button>
                  </div>
                </div>
              )}
              
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="shutdownAfterComplete"
                  checked={configForm.upload.shutdown_after_complete || false}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: {
                      ...configForm.upload,
                      shutdown_after_complete: e.target.checked
                    }
                  })}
                />
                <label htmlFor="shutdownAfterComplete">上传完成后关闭电脑</label>
              </div>
              {configForm.upload.shutdown_after_complete && (
                <div className="form-group">
                  <label>关机延迟:</label>
                  <select
                    value={configForm.upload.shutdown_delay_minutes}
                    onChange={(e) => setConfigForm({
                      ...configForm,
                      upload: {
                        ...configForm.upload,
                        shutdown_delay_minutes: Number(e.target.value)
                      }
                    })}
                  >
                    <option value={10}>10 分钟</option>
                    <option value={30}>30 分钟</option>
                    <option value={60}>1 小时</option>
                  </select>
                </div>
              )}

              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="enableSchedule"
                  checked={configForm.upload.schedule?.enabled || false}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { 
                      ...configForm.upload, 
                      schedule: {
                        enabled: e.target.checked,
                        start_time: configForm.upload.schedule?.start_time || "03:00",
                        end_time: configForm.upload.schedule?.end_time || "07:00",
                        notify_on_start: configForm.upload.schedule?.notify_on_start || false,
                        notify_on_stop: configForm.upload.schedule?.notify_on_stop || false,
                      }
                    }
                  })}
                />
                <label htmlFor="enableSchedule">启用定时上传</label>
              </div>
              
              {(configForm.upload.schedule?.enabled || false) && (
                <div className="schedule-settings">
                  <div className="form-group">
                    <label>开始时间:</label>
                    <input
                      type="time"
                      value={configForm.upload.schedule?.start_time || "03:00"}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { 
                          ...configForm.upload, 
                          schedule: {
                            enabled: configForm.upload.schedule?.enabled || false,
                            start_time: e.target.value,
                            end_time: configForm.upload.schedule?.end_time || "07:00",
                            notify_on_start: configForm.upload.schedule?.notify_on_start || false,
                            notify_on_stop: configForm.upload.schedule?.notify_on_stop || false,
                          }
                        }
                      })}
                    />
                  </div>
                  <div className="form-group">
                    <label>结束时间:</label>
                    <input
                      type="time"
                      value={configForm.upload.schedule?.end_time || "07:00"}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { 
                          ...configForm.upload, 
                          schedule: {
                            enabled: configForm.upload.schedule?.enabled || false,
                            start_time: configForm.upload.schedule?.start_time || "03:00",
                            end_time: e.target.value,
                            notify_on_start: configForm.upload.schedule?.notify_on_start || false,
                            notify_on_stop: configForm.upload.schedule?.notify_on_stop || false,
                          }
                        }
                      })}
                    />
                  </div>
                  <div className="form-group checkbox-group">
                    <input
                      type="checkbox"
                      id="notifyOnStart"
                      checked={configForm.upload.schedule?.notify_on_start || false}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { 
                          ...configForm.upload, 
                          schedule: {
                            enabled: configForm.upload.schedule?.enabled || false,
                            start_time: configForm.upload.schedule?.start_time || "03:00",
                            end_time: configForm.upload.schedule?.end_time || "07:00",
                            notify_on_start: e.target.checked,
                            notify_on_stop: configForm.upload.schedule?.notify_on_stop || false,
                          }
                        }
                      })}
                    />
                    <label htmlFor="notifyOnStart">开始时发送飞书通知</label>
                  </div>
                  <div className="form-group checkbox-group">
                    <input
                      type="checkbox"
                      id="notifyOnStop"
                      checked={configForm.upload.schedule?.notify_on_stop || false}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        upload: { 
                          ...configForm.upload, 
                          schedule: {
                            enabled: configForm.upload.schedule?.enabled || false,
                            start_time: configForm.upload.schedule?.start_time || "03:00",
                            end_time: configForm.upload.schedule?.end_time || "07:00",
                            notify_on_start: configForm.upload.schedule?.notify_on_start || false,
                            notify_on_stop: e.target.checked,
                          }
                        }
                      })}
                    />
                    <label htmlFor="notifyOnStop">结束时发送飞书通知</label>
                  </div>
                  <div className="schedule-notice">
                    ℹ️ 到开始时间自动上传，到结束时间等待当前任务完成后停止
                  </div>
                </div>
              )}
            </div>

            <div className="settings-section">
              <h3>历史记录</h3>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="historyNeverClean"
                  checked={configForm.history.never_clean}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    history: { ...configForm.history, never_clean: e.target.checked }
                  })}
                />
                <label htmlFor="historyNeverClean">永久保留历史记录（不按天数清理）</label>
              </div>
              <div className="form-group">
                <label>历史记录保留天数:</label>
                <input
                  type="number"
                  min="1"
                  max="365"
                  value={configForm.history.retention_days}
                  disabled={configForm.history.never_clean}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    history: { ...configForm.history, retention_days: parseInt(e.target.value) || 30 }
                  })}
                />
                <span className="field-hint">开启永久保留后此选项不生效</span>
              </div>
            </div>

            <div className="settings-section">
              <h3>日志同步</h3>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="enableLogSync"
                  checked={configForm.log_sync?.enabled || false}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    log_sync: { ...configForm.log_sync!, enabled: e.target.checked }
                  })}
                />
                <label htmlFor="enableLogSync">启用日志同步到远程 OpenList</label>
              </div>

              {(configForm.log_sync?.enabled || false) && (
                <div className="log-sync-settings">
                  <div className="form-group">
                    <label>日志 OpenList 服务地址:</label>
                    <input
                      type="text"
                      value={configForm.log_sync?.base_url || ''}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, base_url: e.target.value }
                      })}
                      placeholder="http://your-remote-openlist:5245"
                    />
                  </div>
                  <div className="form-group">
                    <label>用户名:</label>
                    <input
                      type="text"
                      value={configForm.log_sync?.username || ''}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, username: e.target.value }
                      })}
                      placeholder="日志 OpenList 管理员用户名"
                    />
                  </div>
                  <div className="form-group">
                    <label>密码:</label>
                    <div className="password-input-wrapper">
                      <input
                        type={showLogSyncPassword ? "text" : "password"}
                        value={configForm.log_sync?.password || ''}
                        onChange={(e) => setConfigForm({
                          ...configForm,
                          log_sync: { ...configForm.log_sync!, password: e.target.value }
                        })}
                        placeholder="日志 OpenList 密码"
                      />
                      <button
                        type="button"
                        className="password-toggle"
                        onClick={() => setShowLogSyncPassword(!showLogSyncPassword)}
                        aria-label={showLogSyncPassword ? '隐藏密码' : '显示密码'}
                      >
                        <span className={`eye-icon ${showLogSyncPassword ? 'visible' : ''}`} />
                      </button>
                    </div>
                  </div>
                  <div className="form-group">
                    <label>日志存放目录:</label>
                    <input
                      type="text"
                      value={configForm.log_sync?.target_path || ''}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, target_path: e.target.value }
                      })}
                      placeholder="/本地磁盘/openlist-uploader-logs"
                    />
                    <span className="field-hint">日志文件将上传到此目录（覆盖写）</span>
                  </div>
                  <div className="form-group checkbox-group">
                    <input
                      type="checkbox"
                      id="logSyncOnExit"
                      checked={configForm.log_sync?.sync_on_exit || false}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, sync_on_exit: e.target.checked }
                      })}
                    />
                    <label htmlFor="logSyncOnExit">退出程序时自动同步日志</label>
                  </div>
                  <div className="form-group">
                    <label>定时同步间隔（分钟）:</label>
                    <input
                      type="number"
                      min="0"
                      max="1440"
                      value={configForm.log_sync?.sync_interval_minutes ?? 30}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, sync_interval_minutes: parseInt(e.target.value) || 0 }
                      })}
                    />
                    <span className="field-hint">0 = 关闭定时同步；30 = 每 30 分钟自动同步一次。断电/崩溃时最多丢失一个间隔内的日志</span>
                  </div>
                  <div className="form-group checkbox-group">
                    <input
                      type="checkbox"
                      id="logSyncUseProxy"
                      checked={configForm.log_sync?.use_system_proxy || false}
                      onChange={(e) => setConfigForm({
                        ...configForm,
                        log_sync: { ...configForm.log_sync!, use_system_proxy: e.target.checked }
                      })}
                    />
                    <label htmlFor="logSyncUseProxy">使用系统代理（远程 OpenList 才需要）</label>
                  </div>
                  <div className="toolbar-actions">
                    <button
                      onClick={handleLogSyncLogin}
                      className="secondary"
                      disabled={!configForm.log_sync?.base_url || !configForm.log_sync?.username || !configForm.log_sync?.password}
                    >
                      登录测试
                    </button>
                    <button
                      onClick={handleSyncLogs}
                      className="secondary"
                      disabled={logSyncStatus === 'syncing' || !configForm.log_sync?.base_url}
                    >
                      {logSyncStatus === 'syncing' ? '同步中...' : '立即同步日志'}
                    </button>
                    <button
                      onClick={loadLocalLogFiles}
                      className="secondary small"
                    >
                      刷新本地日志列表
                    </button>
                    <button
                      onClick={handleOpenLogFolder}
                      className="secondary small"
                      title="打开本地日志所在文件夹"
                    >
                      打开日志目录
                    </button>
                  </div>
                  {logSyncLoginStatus === 'success' && (
                    <span className="test-result success">{logSyncLoginMessage}</span>
                  )}
                  {logSyncLoginStatus === 'error' && (
                    <span className="test-result error">{logSyncLoginMessage}</span>
                  )}
                  {logSyncStatus === 'success' && (
                    <span className="test-result success">{logSyncMessage}</span>
                  )}
                  {logSyncStatus === 'error' && (
                    <span className="test-result error">{logSyncMessage}</span>
                  )}
                  {configForm.log_sync?.last_sync_at && (
                    <div className="token-info">
                      <span className="token-label">最近同步时间:</span>
                      <code>{formatDateTime(configForm.log_sync.last_sync_at)}</code>
                    </div>
                  )}
                  {configForm.log_sync?.token && (
                    <div className="token-info">
                      <span className="token-label">Token（自动缓存）:</span>
                      <code>{configForm.log_sync.token.substring(0, 20)}...</code>
                    </div>
                  )}
                  {localLogFiles.length > 0 && (
                    <div className="local-log-files">
                      <h4>本地日志文件</h4>
                      <table className="log-files-table">
                        <thead>
                          <tr>
                            <th>文件名</th>
                            <th>大小</th>
                            <th>修改时间</th>
                          </tr>
                        </thead>
                        <tbody>
                          {localLogFiles.map((f, i) => (
                            <tr key={i}>
                              <td>{f.name}</td>
                              <td>{formatFileSize(f.size)}</td>
                              <td>{f.modified ? formatDateTime(f.modified) : '-'}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                  <div className="notification-notice">
                    日志同步到独立的远程 OpenList 实例，不影响上传用的 OpenList。日志文件覆盖写，开发端可通过 OpenList Web 界面或 API 拉取分析。
                  </div>
                </div>
              )}
            </div>

            <div className="settings-actions">
              <button onClick={handleCheckUpdate} className="secondary">
                检查更新
              </button>
              {autoSaveState === 'saving' && <span className="field-hint">保存中…</span>}
              {autoSaveState === 'saved' && <span className="field-hint">已自动保存 {autoSavedAt}</span>}
              {autoSaveState === 'error' && (
                <span className="test-result error">自动保存失败：{autoSaveMessage}（修改任意项后自动重试）</span>
              )}
              {autoSaveState === 'idle' && <span className="field-hint">更改将自动保存，无需手动保存</span>}
            </div>
           <div className="settings-version">
              当前版本：{appVersion}
            </div>
            <div className="form-group checkbox-group">
              <input
                type="checkbox"
                id="checkUpdateOnStartup"
                checked={configForm.upload.check_update_on_startup}
                onChange={(e) => setConfigForm({
                  ...configForm,
                  upload: { ...configForm.upload, check_update_on_startup: e.target.checked }
                })}
              />
              <label htmlFor="checkUpdateOnStartup">启动时自动检查更新</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="autoStartOnBoot"
                  checked={configForm.upload.auto_start_on_boot}
                  onChange={async (e) => {
                    const enabled = e.target.checked;
                    setConfigForm({ ...configForm, upload: { ...configForm.upload, auto_start_on_boot: enabled } });
                    try {
                      await invoke('set_autostart', { enabled });
                      await writeClientLog(`开机自启${enabled ? '已开启' : '已关闭'}`);
                    } catch (error) {
                      const msg = error instanceof Error ? error.message : String(error);
                      await writeClientLog(`设置开机自启失败: ${msg}`);
                      window.alert(`设置开机自启失败: ${msg}`);
                      setConfigForm({ ...configForm, upload: { ...configForm.upload, auto_start_on_boot: !enabled } });
                    }
                  }}
                />
                <label htmlFor="autoStartOnBoot">开机自启动（异常重启后自动恢复）</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="startSilent"
                  checked={configForm.upload.start_silent}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, start_silent: e.target.checked }
                  })}
                />
                <label htmlFor="startSilent">静默启动（不显示主窗口，从托盘唤出；开机自启时始终静默）</label>
              </div>
              <div className="form-group checkbox-group">
                <input
                  type="checkbox"
                  id="progressNotifyEnabled"
                  checked={configForm.upload.progress_notify_enabled}
                  onChange={(e) => setConfigForm({
                    ...configForm,
                    upload: { ...configForm.upload, progress_notify_enabled: e.target.checked }
                  })}
                />
                <label htmlFor="progressNotifyEnabled">上传期间定时发送进度通知</label>
              </div>
              {configForm.upload.progress_notify_enabled && (
                <div className="form-group">
                  <label>通知间隔（分钟）:</label>
                  <input
                    type="number"
                    min="1"
                    max="1440"
                    value={configForm.upload.progress_notify_interval}
                    onChange={(e) => setConfigForm({
                      ...configForm,
                      upload: { ...configForm.upload, progress_notify_interval: parseInt(e.target.value) || 30 }
                    })}
                  />
                </div>
              )}
          </div>
       )}
      </main>
      {downloadingUpdate && (
        <div className="update-download-overlay">
          <div className="update-download-dialog">
            <h3>正在下载更新</h3>
            <div className="update-progress-track">
              <div className="update-progress-fill" style={{ width: `${downloadProgress}%` }} />
            </div>
            <div className="update-progress-info">
              <span>{downloadProgress}%</span>
              {downloadSizeText && <span>{downloadSizeText}</span>}
            </div>
          </div>
       </div>
     )}
      {shutdownDeadline && (
        <div className="shutdown-overlay" onClick={(e) => e.stopPropagation()}>
          <div className="shutdown-dialog">
            <h3>电脑即将关机</h3>
            <p className="shutdown-countdown">{shutdownCountdown}</p>
            <p className="shutdown-hint">上传队列已完成，电脑将自动关闭</p>
            <button className="shutdown-cancel-btn" onClick={handleCancelShutdown}>
              取消关机
            </button>
          </div>
        </div>
      )}
   </div>
 );
}

export default App;
