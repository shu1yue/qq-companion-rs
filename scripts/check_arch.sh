#!/usr/bin/env bash
set -euo pipefail

# qq-companion-rs 工程化架构硬红线门禁脚本
# 检查项：
#   1. 单文件非测试生产代码行数 <= MAX_FILE_LINES (默认 600)
#   2. 单函数非测试生产代码行数 <= MAX_FUNC_LINES (默认 160)
#   3. 除 src/net/ 之外，禁止私自建 reqwest::Client / reqwest::get / 无界 .text().await / .bytes().await
#   4. 禁止非测试代码引入 todo!() / unimplemented!() / 裸 .lock().unwrap()

MAX_FILE_LINES="${MAX_FILE_LINES:-600}"
MAX_FUNC_LINES="${MAX_FUNC_LINES:-160}"

python3 - "$MAX_FILE_LINES" "$MAX_FUNC_LINES" <<'PY'
import glob
import re
import sys

max_file_lines = int(sys.argv[1])
max_func_lines = int(sys.argv[2])
violations = []


def strip_file_strings_and_comments(lines):
    """跨行状态机：准确剔除 Rust 普通字符串、多行字符串、r#\"...\"# 原始字符串、字符字面量及行/块注释。"""
    cleaned_lines = []
    in_str = False
    raw_hashes = None  # None 表示不在原始字符串内；int >= 0 表示 r###" 的 # 数量
    block_comment = 0

    for line in lines:
        out = []
        i = 0
        n = len(line)
        while i < n:
            ch = line[i]
            if block_comment > 0:
                if ch == "/" and i + 1 < n and line[i + 1] == "*":
                    block_comment += 1
                    i += 2
                    continue
                if ch == "*" and i + 1 < n and line[i + 1] == "/":
                    block_comment -= 1
                    i += 2
                    continue
                i += 1
                continue
            if raw_hashes is not None:
                if ch == '"':
                    end_hashes = 0
                    while i + 1 + end_hashes < n and line[i + 1 + end_hashes] == "#" and end_hashes < raw_hashes:
                        end_hashes += 1
                    if end_hashes == raw_hashes:
                        i += 1 + raw_hashes
                        raw_hashes = None
                        continue
                i += 1
                continue
            if in_str:
                if ch == "\\" and i + 1 < n:
                    i += 2
                    continue
                if ch == '"':
                    in_str = False
                i += 1
                continue

            # 行注释与块注释
            if ch == "/" and i + 1 < n and line[i + 1] == "/":
                break
            if ch == "/" and i + 1 < n and line[i + 1] == "*":
                block_comment += 1
                i += 2
                continue
            # 原始字符串 r"..." / r#"..."# / br#"..."# / cr#"..."#
            if ch in ("r", "b", "c") and (i == 0 or not (line[i - 1].isalnum() or line[i - 1] == "_")):
                j = i
                if line[j] in ("b", "c") and j + 1 < n and line[j + 1] == "r":
                    j += 1
                if line[j] == "r":
                    k = j + 1
                    while k < n and line[k] == "#":
                        k += 1
                    if k < n and line[k] == '"':
                        raw_hashes = k - (j + 1)
                        i = k + 1
                        continue
            # 普通字符串 / 字节串
            if ch == '"':
                in_str = True
                i += 1
                continue
            # 单字符字面量（跳过生命周期如 `'a` / `'static`）
            if ch == "'" and i + 2 < n:
                if line[i + 1] == "\\" and i + 3 < n and line[i + 3] == "'":
                    i += 4
                    continue
                if line[i + 1] != "'" and line[i + 2] == "'":
                    i += 3
                    continue
            out.append(ch)
            i += 1
        cleaned_lines.append("".join(out))
    return cleaned_lines


def is_test_mod_header(lines, idx: int) -> bool:
    for j in range(idx + 1, min(len(lines), idx + 4)):
        s = lines[j].strip()
        if not s or s.startswith("#["):
            continue
        return bool(re.match(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+tests\b", s))
    return False


rs_paths = sorted(glob.glob("src/**/*.rs", recursive=True))
if not rs_paths:
    print("❌ Architecture gate failed: no Rust source files matched src/**/*.rs (wrong working directory?)")
    sys.exit(1)

for path in rs_paths:
    with open(path, "r", encoding="utf-8") as f:
        raw_lines = f.readlines()

    # 仅在遇到末尾 `#[cfg(test)] mod tests` 声明块时截断，避免文件顶部偶发 test helper 隐藏剩余生产代码
    prod_lines = []
    for i, line in enumerate(raw_lines):
        if re.match(r"^\s*#\[cfg\(test\)\]", line) and is_test_mod_header(raw_lines, i):
            break
        prod_lines.append(line)

    if len(prod_lines) > max_file_lines:
        violations.append(
            f"[FILE_SIZE] {path}: {len(prod_lines)} production lines (limit {max_file_lines})"
        )

    cleaned_prod = strip_file_strings_and_comments(prod_lines)

    # 检查单函数行数（基于跨行剥离后的纯代码统计花括号深度，且跟踪 []/() 深度避免 `[u8; 4]` 误终止签名）
    cur_fn = None
    fn_start = 0
    brace_depth = 0
    bracket_depth = 0
    paren_depth = 0
    seen_open_brace = False
    fn_decl_re = re.compile(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+)?fn\s+([a-zA-Z0-9_]+)"
    )
    for idx, code_only in enumerate(cleaned_prod, 1):
        if cur_fn is None:
            m = fn_decl_re.match(code_only)
            if m:
                bracket_depth = code_only.count("[") - code_only.count("]")
                paren_depth = code_only.count("(") - code_only.count(")")
                has_top_semi = ";" in code_only and bracket_depth <= 0 and paren_depth <= 0
                if has_top_semi and "{" not in code_only:
                    bracket_depth = 0
                    paren_depth = 0
                    continue
                cur_fn = m.group(1)
                fn_start = idx
                brace_depth = code_only.count("{") - code_only.count("}")
                seen_open_brace = "{" in code_only
                if seen_open_brace and brace_depth <= 0:
                    cur_fn = None
                    seen_open_brace = False
                    bracket_depth = 0
                    paren_depth = 0
        else:
            if not seen_open_brace:
                bracket_depth += code_only.count("[") - code_only.count("]")
                paren_depth += code_only.count("(") - code_only.count(")")
                if ";" in code_only and "{" not in code_only and bracket_depth <= 0 and paren_depth <= 0:
                    cur_fn = None
                    bracket_depth = 0
                    paren_depth = 0
                    continue
            if "{" in code_only:
                seen_open_brace = True
            brace_depth += code_only.count("{") - code_only.count("}")
            if seen_open_brace and brace_depth <= 0:
                fn_len = idx - fn_start + 1
                if fn_len > max_func_lines:
                    violations.append(
                        f"[FUNC_SIZE] {path}:{fn_start} fn {cur_fn}: {fn_len} lines (limit {max_func_lines})"
                    )
                cur_fn = None
                seen_open_brace = False
                bracket_depth = 0
                paren_depth = 0
    if cur_fn is not None and seen_open_brace:
        violations.append(
            f"[FUNC_PARSE] {path}:{fn_start} fn {cur_fn}: unclosed brace depth={brace_depth} at EOF"
        )

    # 检查网络底座收口：除 src/net/ 外禁止裸建 reqwest::Client 或无界读取响应体
    if not path.startswith("src/net/"):
        for idx, code_only in enumerate(cleaned_prod, 1):
            if re.search(
                r"\b(?:reqwest::)?(?:Client::(?:new|builder|default)|ClientBuilder::new|reqwest::get)\s*\(",
                code_only,
            ):
                violations.append(
                    f"[RAW_HTTP_CLIENT] {path}:{idx}: must use crate::net::SafeHttpClient instead of raw reqwest"
                )
            if re.search(r"\.(?:text|bytes)\(\)\.await\b", code_only):
                violations.append(
                    f"[UNBOUNDED_HTTP_BODY] {path}:{idx}: must use crate::net::read_*_limited instead of unbounded .text()/.bytes()"
                )

    # 禁止生产代码出现 todo!() / unimplemented!() / 裸 .lock().unwrap()
    for idx, (raw_line, code_only) in enumerate(zip(prod_lines, cleaned_prod), 1):
        if re.search(r"\b(?:todo|unimplemented)!\(", code_only):
            violations.append(f"[UNFINISHED_MACRO] {path}:{idx}: {raw_line.strip()}")
        if re.search(r"\.lock\(\)\.unwrap\(\)", code_only):
            violations.append(f"[POISONABLE_LOCK] {path}:{idx}: use crate::util::lock_unpoisoned")

if violations:
    print("❌ Architecture gate failed:")
    for v in violations:
        print("  -", v)
    sys.exit(1)

print(
    f"✅ Architecture gate passed (max_file_lines={max_file_lines}, max_func_lines={max_func_lines}, net boundary enforced)"
)
PY
