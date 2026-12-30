#!/usr/bin/env python3
"""生成日志脱敏白名单：src-tauri/src/services/redact_whitelist.txt

脱敏器 redact_cjk_runs 的策略是：日志里任何 >=2 个中文字符的连续段，只要不是
本白名单里的固定文案，就视为敏感名称（文件名/目录名/提示内容）整体替换为 [Nxx]。

白名单来源：
  1. src-tauri/src 下所有 Rust 字符串字面量（后端日志、错误、通知文案）；
  2. src 下 writeClientLog(...) 调用里的字符串/模板字面量（前端日志文案）。
只包含源码里的静态文案，不包含任何运行期数据，因此可以安全入库。

用法（在仓库根目录执行）：python scripts/gen_redact_whitelist.py
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "src-tauri", "src", "services", "redact_whitelist.txt")


def is_cjk(c):
    o = ord(c)
    return (0x4E00 <= o <= 0x9FFF or 0x3400 <= o <= 0x4DBF or
            0x3000 <= o <= 0x303F or 0xFF00 <= o <= 0xFFEF)


def cjk_runs(text):
    """与 log_redact.rs 的 redact_cjk_runs 完全一致的切段规则"""
    runs = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if is_cjk(c):
            j = i
            while j < n and (is_cjk(text[j]) or text[j] == '·' or
                             (text[j] == ' ' and j + 1 < n and is_cjk(text[j + 1]))):
                j += 1
            runs.append(text[i:j])
            i = j
        else:
            i += 1
    return runs


def unescape_rust(body):
    out = []
    i, n = 0, len(body)
    while i < n:
        c = body[i]
        if c != '\\' or i + 1 >= n:
            out.append(c)
            i += 1
            continue
        nx = body[i + 1]
        if nx == '\n':
            # 行续接：反斜杠 + 换行 + 后续空白全部丢弃
            i += 2
            while i < n and body[i] in ' \t\r\n':
                i += 1
            continue
        if nx == '\r' and i + 2 < n and body[i + 2] == '\n':
            i += 3
            while i < n and body[i] in ' \t\r\n':
                i += 1
            continue
        mapped = {'n': '\n', 't': '\t', 'r': '\r', '0': '\0', '\\': '\\',
                  '"': '"', "'": "'"}
        if nx in mapped:
            out.append(mapped[nx])
            i += 2
        elif nx == 'u' and i + 2 < n and body[i + 2] == '{':
            end = body.find('}', i + 3)
            if end < 0:
                i += 2
            else:
                try:
                    out.append(chr(int(body[i + 3:end], 16)))
                except ValueError:
                    pass
                i = end + 1
        else:
            out.append(nx)
            i += 2
    return ''.join(out)


def rust_strings(src):
    """提取 Rust 源码中的全部字符串字面量（跳过注释）"""
    lits = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        # 行注释
        if c == '/' and i + 1 < n and src[i + 1] == '/':
            j = src.find('\n', i)
            i = n if j < 0 else j + 1
            continue
        # 块注释（允许嵌套）
        if c == '/' and i + 1 < n and src[i + 1] == '*':
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src.startswith('/*', i):
                    depth += 1
                    i += 2
                elif src.startswith('*/', i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # 原始字符串 r"..." / r#"..."# / br#"..."#
        m = re.match(r'(?:b|c)?r(#*)"', src[i:])
        if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == '_')):
            hashes = m.group(1)
            body_start = i + m.end()
            close = '"' + hashes
            end = src.find(close, body_start)
            if end < 0:
                break
            lits.append(src[body_start:end])
            i = end + len(close)
            continue
        # 普通字符串（含 b"..." / c"..."）
        if c == '"':
            j = i + 1
            while j < n:
                if src[j] == '\\':
                    j += 2
                    continue
                if src[j] == '"':
                    break
                j += 1
            lits.append(unescape_rust(src[i + 1:j]))
            i = j + 1
            continue
        # 字符字面量：跳过，避免把 ' 当字符串起点
        if c == "'":
            if i + 1 < n and src[i + 1] == '\\':
                j = src.find("'", i + 2)
                i = n if j < 0 else j + 1
                continue
            if i + 2 < n and src[i + 2] == "'":
                i += 3
                continue
            i += 1
            continue
        i += 1
    return lits


def extract_ts_call(src, start):
    """从 writeClientLog 的 '(' 起取到匹配的 ')'，跳过字符串/模板字面量"""
    depth = 0
    i = start
    n = len(src)
    while i < n:
        c = src[i]
        if c in '"\'`':
            q = c
            i += 1
            while i < n:
                if src[i] == '\\':
                    i += 2
                    continue
                if q == '`' and src.startswith('${', i):
                    # 跳过插值表达式（括号配平）
                    d = 1
                    i += 2
                    while i < n and d > 0:
                        if src[i] == '{':
                            d += 1
                        elif src[i] == '}':
                            d -= 1
                        elif src[i] in '"\'`':
                            qq = src[i]
                            i += 1
                            while i < n:
                                if src[i] == '\\':
                                    i += 2
                                    continue
                                if src[i] == qq:
                                    break
                                i += 1
                        i += 1
                    continue
                if src[i] == q:
                    i += 1
                    break
                i += 1
            continue
        if c == '(':
            depth += 1
        elif c == ')':
            depth -= 1
            if depth == 0:
                return src[start + 1:i]
        i += 1
    return src[start + 1:]


def ts_literals_in(call_src):
    lits = []
    i, n = 0, len(call_src)
    while i < n:
        c = call_src[i]
        if c in '"\'`':
            q = c
            j = i + 1
            buf = []
            while j < n:
                if call_src[j] == '\\' and j + 1 < n:
                    nxt = call_src[j + 1]
                    buf.append({'n': '\n', 't': '\t', 'r': '\r'}.get(nxt, nxt))
                    j += 2
                    continue
                if q == '`' and call_src.startswith('${', j):
                    # 插值替换为 ASCII 分隔符，打断中文段
                    buf.append(' X ')
                    d = 1
                    j += 2
                    while j < n and d > 0:
                        if call_src[j] == '{':
                            d += 1
                        elif call_src[j] == '}':
                            d -= 1
                        j += 1
                    continue
                if call_src[j] == q:
                    break
                buf.append(call_src[j])
                j += 1
            lits.append(''.join(buf))
            i = j + 1
            continue
        i += 1
    return lits


def main():
    runs = set()

    # 1) 后端 Rust 字符串
    rs_dir = os.path.join(ROOT, "src-tauri", "src")
    for root, _, files in os.walk(rs_dir):
        for f in files:
            if not f.endswith(".rs"):
                continue
            src = open(os.path.join(root, f), encoding="utf-8", errors="replace").read()
            # 单元测试模块里的示例名称不属于运行期日志文案，避免把测试数据里的名字放进白名单
            cut = src.find("#[cfg(test)]")
            if cut >= 0:
                src = src[:cut]
            for lit in rust_strings(src):
                for r in cjk_runs(lit):
                    if sum(1 for ch in r if is_cjk(ch)) >= 2:
                        runs.add(r)

    # 2) 前端 writeClientLog 调用里的文案
    fe_dir = os.path.join(ROOT, "src")
    for root, _, files in os.walk(fe_dir):
        for f in files:
            if not f.endswith((".ts", ".tsx")):
                continue
            src = open(os.path.join(root, f), encoding="utf-8", errors="replace").read()
            for m in re.finditer(r"writeClientLog\s*\(", src):
                call = extract_ts_call(src, m.end() - 1)
                for lit in ts_literals_in(call):
                    for r in cjk_runs(lit):
                        if sum(1 for ch in r if is_cjk(ch)) >= 2:
                            runs.add(r)

    lines = sorted(runs)
    with open(OUT, "w", encoding="utf-8", newline="\n") as g:
        for r in lines:
            g.write(r + "\n")
    print("whitelist entries:", len(lines), "chars:", sum(len(x) for x in lines))
    shortest = sorted(lines, key=len)[:15]
    print("shortest:", shortest)


if __name__ == "__main__":
    main()
