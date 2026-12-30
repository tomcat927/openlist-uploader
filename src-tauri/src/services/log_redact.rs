use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::utils::log::log;

/// 需要整体脱敏的 key：值可能是文件名、目录名或路径（本地路径 / Alist 路径）
const SENSITIVE_KEYS: &[&str] = &[
    "file=",
    "file_path=",
    "path=",
    "alist_path=",
    "dir_path=",
    "relative_path=",
    "target_path=",
    "target=",
    "target_root=",
    "target_dir=",
    "folder_target=",
    "folder_name=",
    "file_name=",
    "task_name=",
    "out_dir=",
    "src=",
    "rar=",
    "rar_path=",
    "last_alist_path=",
    "alist_last_target=",
    "exe_path=",
    "exe=",
    "reg=",
    "working_dir=",
    "new_path=",
    "original=",
    "renamed=",
];

/// 诊断转储类 key：值可能是整段 JSON / 文件名列表，从 key 后一直脱敏到行尾
const BLOB_KEYS: &[&str] = &["raw=", "body=", "data=", "parts="];

/// 固定文案白名单（scripts/gen_redact_whitelist.py 生成，只含仓库源码里的静态文案）
/// 仅当整段中文与白名单精确匹配时才原样保留，其余中文连续段一律按敏感名称脱敏
const MESSAGE_WHITELIST_RAW: &str = include_str!("redact_whitelist.txt");

/// 日志脱敏器：把文件名/路径/敏感中文段替换为编号占位符，保留结构化技术信息
/// 同一个文件名/路径在整个会话中映射到同一编号，保持日志关联性
pub struct LogRedactor {
    map: HashMap<String, String>,
    counter: usize,
    whitelist: HashSet<&'static str>,
}

impl LogRedactor {
    pub fn new() -> Self {
        let whitelist: HashSet<&'static str> = MESSAGE_WHITELIST_RAW
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        Self { map: HashMap::new(), counter: 0, whitelist }
    }

    fn placeholder_for(&mut self, raw: &str) -> String {
        if let Some(p) = self.map.get(raw) {
            return p.clone();
        }
        self.counter += 1;
        let p = format!("[N{}]", self.counter);
        self.map.insert(raw.to_string(), p.clone());
        p
    }

    /// 脱敏单行日志
    pub fn redact_line(&mut self, line: &str) -> String {
        // 1. key=value：敏感 key 的取值、诊断转储 key 的行尾整段
        let out = self.redact_key_values(line);
        // 2. 裸路径：错误/提示文案里没有 key 的本地路径与 Alist 路径
        let out = self.redact_bare_paths(&out);
        // 3. 中文连续段：不在固定文案白名单里的短中文段（文件/目录名）整体映射
        self.redact_cjk_runs(&out)
    }

    /// 处理 `key=value`：单遍扫描，命中敏感 key 或转储 key 时替换对应取值
    fn redact_key_values(&mut self, line: &str) -> String {
        let bytes = line.as_bytes();
        let mut out = String::with_capacity(line.len() + 16);
        let mut copied = 0usize; // line[..copied] 已原样写入 out
        let mut i = 0usize;
        while i < line.len() {
            let mut hit: Option<(&'static str, bool)> = None;
            if is_key_boundary(bytes, i) {
                for &k in SENSITIVE_KEYS {
                    if line[i..].starts_with(k) {
                        hit = Some((k, false));
                        break;
                    }
                }
                if hit.is_none() {
                    for &k in BLOB_KEYS {
                        if line[i..].starts_with(k) {
                            hit = Some((k, true));
                            break;
                        }
                    }
                }
            }
            let (key, is_blob) = match hit {
                Some(v) => v,
                None => {
                    let ch = line[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                    continue;
                }
            };

            let value_start = i + key.len();
            if is_blob {
                if value_start >= line.len() {
                    break;
                }
                let raw = &line[value_start..];
                if looks_like_placeholder(raw) {
                    i = value_start;
                    continue;
                }
                let ph = self.placeholder_for(raw);
                out.push_str(&line[copied..value_start]);
                out.push_str(&ph);
                copied = line.len();
                break;
            }

            let (mask_start, mask_end, next_i) = kv_value_range(line, value_start);
            if mask_end <= mask_start {
                i = next_i;
                continue;
            }
            let raw = &line[mask_start..mask_end];
            // 空值/纯数字/已是占位符的不再重复脱敏
            if raw.chars().all(|c| c.is_ascii_digit()) || looks_like_placeholder(raw) {
                i = next_i;
                continue;
            }
            let ph = self.placeholder_for(raw);
            out.push_str(&line[copied..mask_start]);
            out.push_str(&ph);
            copied = mask_end;
            i = next_i;
        }
        out.push_str(&line[copied..]);
        out
    }

    /// 替换没有 key= 包裹的裸路径（盘符路径、UNC、POSIX 绝对路径）
    fn redact_bare_paths(&mut self, line: &str) -> String {
        let mut out = String::with_capacity(line.len() + 16);
        let mut copied = 0usize;
        let mut i = 0usize;
        let mut prev: Option<char> = None;
        while i < line.len() {
            let c = line[i..].chars().next().unwrap();
            if is_bare_path_start(line, i, prev) {
                let end = bare_path_end(line, i);
                if end > i {
                    let raw = &line[i..end];
                    let ph = self.placeholder_for(raw);
                    out.push_str(&line[copied..i]);
                    out.push_str(&ph);
                    copied = end;
                    prev = line[i..end].chars().last();
                    i = end;
                    continue;
                }
            }
            prev = Some(c);
            i += c.len_utf8();
        }
        out.push_str(&line[copied..]);
        out
    }

    /// 兜底：替换不在固定文案白名单里的 >=2 个连续中文字符段
    fn redact_cjk_runs(&mut self, line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let mut result = String::with_capacity(line.len() + 16);
        let mut i = 0usize;
        while i < chars.len() {
            if is_cjk(chars[i]) {
                let start = i;
                while i < chars.len()
                    && (is_cjk(chars[i])
                        || chars[i] == '·'
                        || (chars[i] == ' '
                            && i + 1 < chars.len()
                            && is_cjk(chars[i + 1])))
                {
                    i += 1;
                }
                let run: String = chars[start..i].iter().collect();
                let cjk_count = run.chars().filter(|c| is_cjk(*c)).count();
                if cjk_count < 2 || self.whitelist.contains(run.as_str()) {
                    result.push_str(&run);
                } else {
                    let p = self.placeholder_for(&run);
                    result.push_str(&p);
                }
            } else {
                result.push(chars[i]);
                i += 1;
            }
        }
        result
    }
}

/// key 左侧必须是词边界，避免 `path=` 命中 `file_path=` 这类更长 key 的内部
fn is_key_boundary(bytes: &[u8], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let b = bytes[i - 1];
    !(b.is_ascii_alphanumeric() || b == b'_')
}

/// 解析非转储 `key=` 后的取值范围，返回 (脱敏起点, 脱敏终点, 下一扫描位置)
/// 引号包裹时只脱敏引号内部；无引号时取到行尾或 `, ` / ` -> ` 分隔
fn kv_value_range(line: &str, value_start: usize) -> (usize, usize, usize) {
    if value_start >= line.len() {
        return (value_start, value_start, value_start);
    }
    let rest = &line[value_start..];
    let first = rest.chars().next().unwrap();
    if first == '\'' || first == '"' {
        if let Some(close) = rest[1..].find(first) {
            let end = value_start + 1 + close + 1; // 含结束引号
            return (value_start + 1, end - 1, end);
        }
    }
    let mut end = line.len();
    if let Some(p) = rest.find(", ") {
        end = value_start + p;
    }
    if let Some(p) = rest.find(" -> ") {
        let cand = value_start + p;
        if cand < end {
            end = cand;
        }
    }
    (value_start, end, end)
}

/// 判断是否已是 `[N12]` 形式的占位符（避免对脱敏产物再次脱敏时套娃）
fn looks_like_placeholder(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 4
        && b[0] == b'['
        && b[1] == b'N'
        && b[b.len() - 1] == b']'
        && b[2..b.len() - 1].iter().all(|c| c.is_ascii_digit())
}

/// 判断当前位置是否是一个裸路径的起点
fn is_bare_path_start(line: &str, i: usize, prev: Option<char>) -> bool {
    let rest = &line[i..];
    let c = rest.chars().next().unwrap();
    // Windows 盘符路径：C:\... 或 C:/...
    if c.is_ascii_alphabetic() {
        // 紧跟在字母/数字后的 X:/ 是 URL scheme（如 https://），不当成盘符路径
        if matches!(prev, Some(p) if p.is_ascii_alphanumeric()) {
            return false;
        }
        let mut it = rest.chars();
        it.next();
        if it.next() == Some(':') {
            return matches!(it.next(), Some('\\') | Some('/'));
        }
        return false;
    }
    // UNC 路径：\\server\share
    if rest.starts_with("\\\\") {
        return true;
    }
    // POSIX 绝对路径：/foo/bar
    if c == '/' {
        let next = rest[1..].chars().next();
        let next_ok = matches!(next, Some(n) if n != '/' && n != ' ' && n != '\t');
        if !next_ok {
            return false;
        }
        // /api/... 是服务端接口路径，不是用户路径
        if rest.starts_with("/api/") {
            return false;
        }
        return matches!(
            prev,
            Some(' ') | Some('\t') | Some(':') | Some('=') | Some('(') | Some('（')
                | Some('\'') | Some('"') | Some('[') | Some(']') | Some(')') | Some('）')
        );
    }
    false
}

/// 裸路径的结束位置：行尾、`, `、` -> `，或中文句读
fn bare_path_end(line: &str, start: usize) -> usize {
    let mut i = start;
    while i < line.len() {
        let rest = &line[i..];
        let c = rest.chars().next().unwrap();
        if matches!(c, '，' | '。' | '；' | '：' | '、' | '"' | '\'') {
            break;
        }
        // 方括号包裹的路径（如错误信息里的 make dir [/a/b]）：只在 ] 后跟分隔符时结束，
        // 文件名里的 [xxx] 段不截断，避免漏掉后续片段
        if c == ']' {
            let nxt = rest[1..].chars().next();
            if matches!(nxt, None | Some(':') | Some(' ') | Some(',') | Some(';')) {
                break;
            }
        }
        if c == ',' && rest[1..].starts_with(' ') {
            break;
        }
        if rest.starts_with(" -> ") {
            break;
        }
        i += c.len_utf8();
    }
    i
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF   // CJK 基本区
        | 0x3400..=0x4DBF // 扩展 A
        | 0x3000..=0x303F // CJK 标点（含【】（））
        | 0xFF00..=0xFFEF // 全角字符
    )
}

/// 生成脱敏版日志文件：读取 src 文件逐行脱敏，写入 dst，返回 dst 路径
pub fn generate_redacted_log(src: &Path, dst_dir: &Path) -> Option<PathBuf> {
    let content = match fs::read_to_string(src) {
        Ok(c) => c,
        Err(e) => {
            log(&format!("脱敏日志：读取原文失败: {}, error={}", src.display(), e));
            return None;
        }
    };

    let mut redactor = LogRedactor::new();
    let mut out = String::with_capacity(content.len() + 1024);
    for line in content.lines() {
        out.push_str(&redactor.redact_line(line));
        out.push('\n');
    }

    if let Err(e) = fs::create_dir_all(dst_dir) {
        log(&format!("脱敏日志：创建临时目录失败: {}", e));
        return None;
    }
    let dst = dst_dir.join(src.file_name()?);
    if let Err(e) = fs::write(&dst, out) {
        log(&format!("脱敏日志：写入失败: {}, error={}", dst.display(), e));
        return None;
    }
    Some(dst)
}
