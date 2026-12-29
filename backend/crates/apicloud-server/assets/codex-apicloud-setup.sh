#!/usr/bin/env bash
# Codex APICloud Setup — non-destructive configuration manager (macOS / Linux)
#
# Run:  bash <(curl -fsSL '__APICLOUD_ORIGIN__/codex-apicloud-setup.sh')
#
# After launch, pick a menu item:
#   1..7 = switch to an APICloud model   8 = remove APICloud config (preserves all other sections)
#
# Preserves existing mcp_servers, profiles, projects, multiline strings, and other sections in config.toml.
# Compatible with macOS bash 3.2+, BSD awk, and Linux.

set -uo pipefail

# The whole script is wrapped in { }: bash reads the entire file before executing,
# which avoids curl exiting with (23) write errors when the user hits Ctrl+C
# in the bash <(curl ...) scenario.
{
  # Restrict permissions on all newly created files/backups/temps to owner-only (R2-083)
  umask 077

  APICLOUD_ORIGIN="__APICLOUD_ORIGIN__"
  APICLOUD_BASE_URL="__APICLOUD_BASE_URL__"

  # ANSI colors when connected to a terminal
  if [ -t 1 ]; then
    C_RESET='\033[0m'
    C_BOLD='\033[1m'
    C_BLUE='\033[34m'
    C_GREEN='\033[32m'
    C_YELLOW='\033[33m'
    C_RED='\033[31m'
    C_DIM='\033[2m'
  else
    C_RESET='' C_BOLD='' C_BLUE='' C_GREEN='' C_YELLOW='' C_RED='' C_DIM=''
  fi

  info()  { printf "%b[APICloud]%b %s\n" "$C_BLUE" "$C_RESET" "$1"; }
  ok()    { printf "%b[  OK  ]%b %s\n" "$C_GREEN" "$C_RESET" "$1"; }
  warn()  { printf "%b[ WARN ]%b %s\n" "$C_YELLOW" "$C_RESET" "$1"; }
  err()   { printf "%b[ ERR  ]%b %s\n" "$C_RED" "$C_RESET" "$1" >&2; }

  # Resolve CODEX_HOME or validate HOME cleanly (R2-116, R2-154)
  if [ -n "${CODEX_HOME:-}" ]; then
    CODEX_DIR="$CODEX_HOME"
  elif [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
    CODEX_DIR="${HOME}/.codex"
  else
    err "环境变量 HOME 无效或未设置，且未指定 CODEX_HOME，无法定位 Codex 配置目录。"
    exit 1
  fi
  CONFIG_FILE="${CODEX_DIR}/config.toml"
  BACKUP_FILE="${CODEX_DIR}/config.toml.apicloud.bak"

  # Track temporary files & TTY echo state for guaranteed cleanup on EXIT/INT/TERM (R2-083, R2-087)
  CLEANUP_FILES=()
  TTY_ECHO_MUTED=0

  register_temp_file() {
    CLEANUP_FILES+=("$1")
  }

  cleanup_on_exit() {
    if [ "${TTY_ECHO_MUTED:-0}" = "1" ]; then
      stty echo < /dev/tty 2>/dev/null || stty echo 2>/dev/null || true
      TTY_ECHO_MUTED=0
    fi
    local f
    if [ "${#CLEANUP_FILES[@]}" -gt 0 ]; then
      for f in "${CLEANUP_FILES[@]}"; do
        [ -n "$f" ] && rm -f "$f" 2>/dev/null || true
      done
    fi
  }
  trap 'cleanup_on_exit' EXIT
  trap 'cleanup_on_exit; exit 130' INT
  trap 'cleanup_on_exit; exit 143' TERM

  # Probe whether /dev/tty is truly openable (not just readable in container/headless CI)
  has_usable_tty() {
    (: < /dev/tty) 2>/dev/null
  }

  # Read interactive input safely even under `bash <(curl ...)`
  read_tty() {
    local prompt="$1"
    local var_name="$2"
    local input_val=""
    if has_usable_tty; then
      printf "%s" "$prompt" > /dev/tty
      IFS= read -r input_val < /dev/tty || return 1
    else
      printf "%s" "$prompt"
      IFS= read -r input_val || return 1
    fi
    printf -v "$var_name" '%s' "$input_val"
  }

  # Read secret input silently without echoing to terminal (macOS bash 3.2 & Linux safe; no `read -rs`).
  # Guaranteed TTY echo restoration on Ctrl+C / SIGTERM / EXIT via global trap state (R2-087).
  read_tty_secret() {
    local prompt="$1"
    local var_name="$2"
    local input_val=""
    if has_usable_tty; then
      printf "%s" "$prompt" > /dev/tty
      TTY_ECHO_MUTED=1
      stty -echo < /dev/tty 2>/dev/null || true
      if ! IFS= read -r input_val < /dev/tty; then
        stty echo < /dev/tty 2>/dev/null || true
        TTY_ECHO_MUTED=0
        printf "\n" > /dev/tty
        return 1
      fi
      stty echo < /dev/tty 2>/dev/null || true
      TTY_ECHO_MUTED=0
      printf "\n" > /dev/tty
    else
      printf "%s" "$prompt"
      if [ -t 0 ]; then
        TTY_ECHO_MUTED=1
        stty -echo 2>/dev/null || true
        if ! IFS= read -r input_val; then
          stty echo 2>/dev/null || true
          TTY_ECHO_MUTED=0
          printf "\n"
          return 1
        fi
        stty echo 2>/dev/null || true
        TTY_ECHO_MUTED=0
      else
        IFS= read -r input_val || return 1
      fi
      printf "\n"
    fi
    printf -v "$var_name" '%s' "$input_val"
  }

  # Trim leading/trailing ASCII whitespace and CR (R2-116)
  trim_input() {
    printf '%s' "$1" | awk '
      {
        gsub(/\r/, "")
        sub(/^[ \t]+/, "")
        sub(/[ \t]+$/, "")
        printf "%s", $0
      }
    '
  }

  # Resolve symlink destination with bounded hop count (<=16) so atomic `mv` preserves dotfiles symlinks (R2-153, R2-249)
  resolve_config_target() {
    local path="$1"
    if [ ! -L "$path" ]; then
      printf '%s' "$path"
      return 0
    fi
    local cur="$path"
    local depth=0
    while [ -L "$cur" ]; do
      if [ "$depth" -ge 16 ]; then
        err "检测到超过 16 层的符号链接循环，已拒绝写入: ${path}"
        return 1
      fi
      local target
      target="$(readlink "$cur" 2>/dev/null || true)"
      if [ -z "$target" ]; then
        err "无法解析符号链接目标: ${cur}"
        return 1
      fi
      case "$target" in
        /*) cur="$target" ;;
        *)  cur="$(dirname "$cur")/$target" ;;
      esac
      depth=$((depth + 1))
    done
    printf '%s' "$cur"
  }

  # Validate target path safety: must not be a directory, must be owned by current user, and respect read-only mode (R2-153, R2-249)
  validate_writable_target() {
    local target="$1"
    if [ -d "$target" ]; then
      err "目标路径是目录而非文件，拒绝写入: ${target}"
      return 1
    fi
    if [ -e "$target" ]; then
      if [ ! -O "$target" ]; then
        err "目标配置文件不属于当前用户，拒绝修改: ${target}"
        return 1
      fi
      if [ ! -w "$target" ]; then
        err "目标配置文件为只读（无写权限），拒绝强制覆盖: ${target}"
        return 1
      fi
    fi
    return 0
  }

  # Sanitize API key: strip leading/trailing ASCII spaces, CR/LF, UTF-8 NBSP (U+00A0) and full-width space (U+3000);
  # reject any remaining non-ASCII or control characters (R2-155, R2-249).
  sanitize_api_key() {
    LC_ALL=C awk '
      {
        gsub(/\r/, "")
        # Strip leading/trailing ASCII space/tab, UTF-8 NBSP (\302\240), and full-width space (\343\200\200)
        while (sub(/^([ \t]|\302\240|\343\200\200)+/, "") > 0) {}
        while (sub(/([ \t]|\302\240|\343\200\200)+$/, "") > 0) {}
        if (length($0) > 0) {
          n = length($0)
          for (i = 1; i <= n; i++) {
            ch = substr($0, i, 1)
            # Only allow visible ASCII 0x21 (!)..0x7E (~) inside API key
            if (ch < "!" || ch > "~") {
              exit 2
            }
          }
          printf "%s", $0
          exit 0
        }
      }
    '
  }

  # Extract existing bearer token STRICTLY inside [model_providers.OpenAI]
  # Supports UTF-8 BOM, multiline string tracking, bracket tracking, [[array_table]] reset, and single/double quotes (R2-081, R2-085)
  detect_existing_key() {
    if [ ! -f "$CONFIG_FILE" ] || [ -d "$CONFIG_FILE" ]; then
      return 0
    fi
    LC_ALL=C awk '
      function normalize_header_key(line,    i, n, ch, is_arr, in_dq1, in_sq1, esc, seg, seg_count, parts, rest) {
        n = length(line)
        i = 1
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == "\t")) i++
        if (i > n || substr(line, i, 1) != "[") return ""
        is_arr = 0
        if (i + 1 <= n && substr(line, i + 1, 1) == "[") {
          is_arr = 1
          i += 2
        } else {
          i += 1
        }
        in_dq1 = 0; in_sq1 = 0; esc = 0; seg = ""; seg_count = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          if (in_dq1) {
            if (esc) { seg = seg ch; esc = 0 }
            else if (ch == "\\") { esc = 1 }
            else if (ch == "\"") { in_dq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (in_sq1) {
            if (ch == "'\''") { in_sq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (ch == "\"") { in_dq1 = 1; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; i++; continue }
          if (ch == " " || ch == "\t") { i++; continue }
          if (ch == "#") return ""
          if (ch == "[") return ""
          if (ch == ".") {
            seg_count++; parts[seg_count] = seg; seg = ""
            i++; continue
          }
          if (ch == "]") {
            if (is_arr) {
              if (i + 1 > n || substr(line, i + 1, 1) != "]") return ""
              rest = substr(line, i + 2)
            } else {
              rest = substr(line, i + 1)
            }
            if (!(rest ~ /^[ \t]*(#.*)?$/)) return ""
            seg_count++; parts[seg_count] = seg
            if (!is_arr && seg_count == 2 && parts[1] == "model_providers" && parts[2] == "OpenAI") return "OPENAI"
            return "OTHER"
          }
          seg = seg ch
          i++
        }
        return ""
      }

      function scan_state(line,    i, n, ch, tri, in_sq1, in_dq1, esc, qrun, close_cnt) {
        n = length(line)
        i = 1; in_sq1 = 0; in_dq1 = 0; esc = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          tri = (i + 2 <= n) ? substr(line, i, 3) : ""
          if (in_dq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (tri == "\"\"\"") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "\"") qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_dq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (in_sq) {
            if (tri == "'\'''\'''\''") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "'\''") qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_sq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (in_dq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (ch == "\"") { in_dq1 = 0 }
            i++; continue
          }
          if (in_sq1) {
            if (ch == "'\''") { in_sq1 = 0 }
            i++; continue
          }
          if (ch == "#") break
          if (tri == "\"\"\"") { in_dq = 1; i += 3; continue }
          if (tri == "'\'''\'''\''") { in_sq = 1; i += 3; continue }
          if (ch == "\"") { in_dq1 = 1; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; i++; continue }
          if (ch == "[") bracket_depth++
          else if (ch == "]" && bracket_depth > 0) bracket_depth--
          i++
        }
      }

      BEGIN { in_openai = 0; in_dq = 0; in_sq = 0; bracket_depth = 0 }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        in_multiline = (in_dq || in_sq)

        if (!in_multiline && bracket_depth == 0) {
          h = normalize_header_key(line)
          if (h == "OPENAI") { in_openai = 1; next }
          if (h == "OTHER") { in_openai = 0; next }

          if (in_openai && line ~ /^[ \t]*experimental_bearer_token[ \t]*=[ \t]*"/) {
            val = line
            sub(/^[ \t]*experimental_bearer_token[ \t]*=[ \t]*"/, "", val)
            out = ""; esc = 0; n = length(val)
            for (i = 1; i <= n; i++) {
              ch = substr(val, i, 1)
              if (esc) {
                if (ch == "n" || ch == "r") out = out ""
                else if (ch == "t") out = out "\t"
                else out = out ch
                esc = 0
              } else if (ch == "\\") {
                esc = 1
              } else if (ch == "\"") {
                break
              } else {
                out = out ch
              }
            }
            print out
            exit 0
          }
          if (in_openai && line ~ /^[ \t]*experimental_bearer_token[ \t]*=[ \t]*'\''/) {
            val = line
            sub(/^[ \t]*experimental_bearer_token[ \t]*=[ \t]*'\''/, "", val)
            idx = index(val, "'\''")
            if (idx > 0) {
              print substr(val, 1, idx - 1)
              exit 0
            }
          }
        }
        scan_state(line)
      }
    ' "$CONFIG_FILE"
  }

  # Escape a string for safe inclusion inside TOML double quotes & curl --config double quotes.
  # Rejects/escapes all ASCII control bytes 0x00..0x1F and 0x7F (R2-249).
  toml_escape() {
    LC_ALL=C awk '
      BEGIN {
        for (i = 0; i < 128; i++) ord[sprintf("%c", i)] = i
        first = 1
      }
      {
        if (!first) printf "\\n"
        first = 0
        n = length($0)
        for (i = 1; i <= n; i++) {
          ch = substr($0, i, 1)
          code = (ch in ord) ? ord[ch] : -1
          if (ch == "\\") printf "\\\\"
          else if (ch == "\"") printf "\\\""
          else if (code == 8) printf "\\b"
          else if (code == 9) printf "\\t"
          else if (code == 10) printf "\\n"
          else if (code == 12) printf "\\f"
          else if (code == 13) printf "\\r"
          else if (code >= 0 && (code < 32 || code == 127)) printf "\\u%04x", code
          else printf "%s", ch
        }
      }
    ' <<EOF
$1
EOF
  }

  # Warn & require confirmation before transmitting/storing bearer token over non-loopback plain HTTP (R2-249)
  confirm_transport_security() {
    case "$APICLOUD_BASE_URL" in
      https://*) return 0 ;;
      http://localhost:*|http://localhost/*|http://localhost|http://127.0.0.1:*|http://127.0.0.1/*|http://127.0.0.1|http://\[::1\]:*|http://\[::1\]/*|http://\[::1\])
        return 0
        ;;
    esac
    if [ "${APICLOUD_ALLOW_INSECURE_HTTP:-0}" = "1" ]; then
      warn "当前网关地址使用明文 HTTP (${APICLOUD_BASE_URL})，已通过 APICLOUD_ALLOW_INSECURE_HTTP=1 显式放行。"
      return 0
    fi
    warn "安全警告：当前网关地址使用明文 HTTP (${APICLOUD_BASE_URL})，API Key 将在网络上以明文传输！"
    local ans=""
    if ! read_tty "确认继续使用明文 HTTP？[y/N]: " ans; then
      err "已取消明文 HTTP 配置。"
      return 1
    fi
    ans="$(trim_input "$ans")"
    case "$ans" in
      y|Y|yes|YES) return 0 ;;
      *)
        err "已取消明文 HTTP 配置（请优先使用 HTTPS 网关地址）。"
        return 1
        ;;
    esac
  }

  prompt_api_key() {
    local existing_key=""
    if [ -n "${APICLOUD_API_KEY:-}" ]; then
      if ! SELECTED_KEY="$(printf '%s\n' "$APICLOUD_API_KEY" | sanitize_api_key)"; then
        err "环境变量 APICLOUD_API_KEY 包含非法控制字符或非 ASCII 字符。"
        return 1
      fi
      if [ -z "$SELECTED_KEY" ]; then
        err "环境变量 APICLOUD_API_KEY 内容无效或为空。"
        return 1
      fi
      ok "已从环境变量 APICLOUD_API_KEY 读取密钥 (${SELECTED_KEY:0:8}...)"
      return 0
    fi

    existing_key="$(detect_existing_key || true)"
    if [ -n "$existing_key" ]; then
      # Sanitize existing key BEFORE rendering masked prefix to prevent terminal escape injection (R2-249)
      if ! existing_key="$(printf '%s\n' "$existing_key" | sanitize_api_key)"; then
        existing_key=""
      fi
    fi

    if [ -n "$existing_key" ] && [ "$existing_key" != "sk-your-apicloud-key" ]; then
      local masked="${existing_key:0:10}..."
      local input_key=""
      read_tty_secret "请输入 APICloud API Key (直接回车沿用当前 ${masked}，输入不可见): " input_key || return 1
      if [ -z "$input_key" ]; then
        SELECTED_KEY="$existing_key"
        return 0
      fi
      SELECTED_KEY="$input_key"
    else
      local input_key=""
      read_tty_secret "请输入 APICloud API Key (sk-...，输入不可见): " input_key || return 1
      SELECTED_KEY="$input_key"
    fi

    if ! SELECTED_KEY="$(printf '%s\n' "$SELECTED_KEY" | sanitize_api_key)"; then
      err "API Key 包含非法字符（仅允许可见 ASCII 字符，请检查是否误复制了不可见字符或中文）。"
      return 1
    fi
    if [ -z "$SELECTED_KEY" ]; then
      err "API Key 不能为空。"
      return 1
    fi
    return 0
  }

  LAST_TS_BACKUP=""
  backup_existing_config() {
    if ! mkdir -p "$CODEX_DIR"; then
      err "无法创建目录: ${CODEX_DIR}"
      return 1
    fi
    chmod 700 "$CODEX_DIR" 2>/dev/null || true
    LAST_TS_BACKUP=""
    if [ -f "$CONFIG_FILE" ] && [ ! -d "$CONFIG_FILE" ]; then
      if [ ! -e "$BACKUP_FILE" ] && [ ! -L "$BACKUP_FILE" ]; then
        if ! cp "$CONFIG_FILE" "$BACKUP_FILE"; then
          err "创建首次配置备份失败: ${BACKUP_FILE}"
          return 1
        fi
        chmod 600 "$BACKUP_FILE" 2>/dev/null || true
        info "已保存首次配置备份至 ${BACKUP_FILE}"
      elif [ -L "$BACKUP_FILE" ] || [ -d "$BACKUP_FILE" ]; then
        warn "跳过异常首次备份路径（非普通文件）: ${BACKUP_FILE}"
      fi

      local ts_now=""
      ts_now="$(date +%Y%m%d-%H%M%S)"
      local ts_prefix="${CODEX_DIR}/config.toml.apicloud.${ts_now}-$$"
      if ! LAST_TS_BACKUP="$(mktemp "${ts_prefix}.XXXXXX")"; then
        err "无法创建安全时间戳备份文件。"
        return 1
      fi
      if ! cp "$CONFIG_FILE" "$LAST_TS_BACKUP"; then
        rm -f "$LAST_TS_BACKUP" 2>/dev/null || true
        err "备份当前配置失败: ${LAST_TS_BACKUP}"
        return 1
      fi
      chmod 600 "$LAST_TS_BACKUP" 2>/dev/null || true
      info "已备份当前配置至 ${LAST_TS_BACKUP}"

      # Safe whitespace-proof backup rotation (keep 5 newest timestamped backups, R2-086)
      local backups=()
      local bfile=""
      for bfile in "${CODEX_DIR}"/config.toml.apicloud.[0-9]*; do
        [ -f "$bfile" ] && [ ! -L "$bfile" ] && backups+=("$bfile")
      done
      local total="${#backups[@]}"
      if [ "$total" -gt 5 ]; then
        local remove_count=$((total - 5))
        local i=0
        while [ "$i" -lt "$remove_count" ]; do
          rm -f "${backups[$i]}" 2>/dev/null || true
          i=$((i + 1))
        done
      fi
    fi
    return 0
  }

  # Validate TOML syntax using python3 tomllib (3.11+) when available, plus built-in awk structural check (R2-080)
  validate_toml_syntax() {
    local target="$1"
    # Built-in structural verification (works on macOS Python 3.9 and minimal Linux containers without tomllib)
    if ! LC_ALL=C awk '
      BEGIN { in_dq = 0; in_sq = 0; bracket_depth = 0; brace_depth = 0; bad = 0 }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        n = length(line); i = 1; in_dq1 = 0; in_sq1 = 0; esc = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          tri = (i + 2 <= n) ? substr(line, i, 3) : ""
          if (in_dq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (tri == "\"\"\"") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "\"") qrun++
              in_dq = 0; i += ((qrun > 5) ? 5 : qrun); continue
            }
            i++; continue
          }
          if (in_sq) {
            if (tri == "'\'''\'''\''") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "'\''") qrun++
              in_sq = 0; i += ((qrun > 5) ? 5 : qrun); continue
            }
            i++; continue
          }
          if (in_dq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (ch == "\"") { in_dq1 = 0 }
            i++; continue
          }
          if (in_sq1) {
            if (ch == "'\''") { in_sq1 = 0 }
            i++; continue
          }
          if (ch == "#") break
          if (tri == "\"\"\"") { in_dq = 1; i += 3; continue }
          if (tri == "'\'''\'''\''") { in_sq = 1; i += 3; continue }
          if (ch == "\"") { in_dq1 = 1; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; i++; continue }
          if (ch == "[") bracket_depth++
          else if (ch == "]") { if (bracket_depth > 0) bracket_depth--; else bad = 1 }
          else if (ch == "{") brace_depth++
          else if (ch == "}") { if (brace_depth > 0) brace_depth--; else bad = 1 }
          i++
        }
        if (in_dq1 || in_sq1) bad = 1
      }
      END {
        if (bad || in_dq || in_sq || bracket_depth != 0 || brace_depth != 0) exit 1
      }
    ' "$target"; then
      return 1
    fi

    if command -v python3 >/dev/null 2>&1; then
      python3 - "$target" <<'PY' >/dev/null 2>&1
import sys
try:
    import tomllib
except ImportError:
    sys.exit(0)
with open(sys.argv[1], "rb") as f:
    tomllib.load(f)
PY
      return $?
    fi
    return 0
  }

  # Collapse leading/trailing blank lines and collapse 2+ consecutive blank lines into 1
  normalize_blank_lines() {
    local src="$1"
    local dst="$2"
    awk '
      {
        if ($0 ~ /^[[:space:]]*$/) {
          if (seen_non_empty) pending_blank = 1
        } else {
          if (pending_blank) {
            print ""
            pending_blank = 0
          }
          print $0
          seen_non_empty = 1
        }
      }
    ' "$src" > "$dst"
  }

  # Full TOML-1.0-aware splitter (BSD awk & GNU awk compatible):
  # - Strips UTF-8 BOM on line 1 (R2-081)
  # - Passes file paths via ENVIRON (immune to `-v` backslash escapes, R2-082)
  # - Tracks bracket_depth & brace_depth ALWAYS (even inside sections, R2-080)
  # - Strips multiline managed keys cleanly without leaving orphan lines (R2-080)
  # - Strips quoted/dotted top-level conflicts (`"model"`, `model_providers.OpenAI.*`, R2-080)
  # - Strips both `[model_providers.OpenAI*]` and `[[model_providers.OpenAI*]]` (R2-154)
  # - Fails closed (exit 2) if input TOML has unclosed quotes/brackets at EOF (R2-154)
  strip_apicloud_toml() {
    local src_file="$1"
    local out_top="$2"
    local out_sections="$3"
    local mode="${4:-write}"
    local out_catalog_flag="${5:-}"
    : > "$out_top" || return 1
    : > "$out_sections" || return 1
    if [ -n "$out_catalog_flag" ]; then
      : > "$out_catalog_flag" || return 1
    fi
    if [ ! -f "$src_file" ]; then
      return 0
    fi

    # Restore-mode pre-scan with full multiline string & bracket state machine (R2-081, R2-084)
    local preserve_user_model="0"
    if [ "$mode" = "restore" ]; then
      preserve_user_model="$(LC_ALL=C awk '
        function scan_pre(line,    i, n, ch, tri, in_sq1, in_dq1, esc, qrun) {
          n = length(line); i = 1; in_sq1 = 0; in_dq1 = 0; esc = 0
          while (i <= n) {
            ch = substr(line, i, 1)
            tri = (i + 2 <= n) ? substr(line, i, 3) : ""
            if (in_dq) {
              if (esc) { esc = 0; i++; continue }
              if (ch == "\\") { esc = 1; i++; continue }
              if (tri == "\"\"\"") {
                qrun = 0
                while (i + qrun <= n && substr(line, i + qrun, 1) == "\"") qrun++
                in_dq = 0; i += ((qrun > 5) ? 5 : qrun); continue
              }
              i++; continue
            }
            if (in_sq) {
              if (tri == "'\'''\'''\''") {
                qrun = 0
                while (i + qrun <= n && substr(line, i + qrun, 1) == "'\''") qrun++
                in_sq = 0; i += ((qrun > 5) ? 5 : qrun); continue
              }
              i++; continue
            }
            if (in_dq1) {
              if (esc) { esc = 0; i++; continue }
              if (ch == "\\") { esc = 1; i++; continue }
              if (ch == "\"") { in_dq1 = 0 }
              i++; continue
            }
            if (in_sq1) {
              if (ch == "'\''") { in_sq1 = 0 }
              i++; continue
            }
            if (ch == "#") break
            if (tri == "\"\"\"") { in_dq = 1; i += 3; continue }
            if (tri == "'\'''\'''\''") { in_sq = 1; i += 3; continue }
            if (ch == "\"") { in_dq1 = 1; i++; continue }
            if (ch == "'\''") { in_sq1 = 1; i++; continue }
            if (ch == "[") bracket_depth++
            else if (ch == "]" && bracket_depth > 0) bracket_depth--
            i++
          }
        }
        BEGIN { in_sec = 0; in_dq = 0; in_sq = 0; bracket_depth = 0; found_non_openai = 0 }
        {
          line = $0
          if (NR == 1) sub(/^\357\273\277/, "", line)
          sub(/\r$/, "", line)
          if (!in_dq && !in_sq && bracket_depth == 0) {
            if (line ~ /^[ \t]*\[/) {
              in_sec = 1
            } else if (!in_sec && line ~ /^[ \t]*("model_provider"|'\''model_provider'\''|model_provider)[ \t]*=/) {
              val = line
              sub(/^[ \t]*("model_provider"|'\''model_provider'\''|model_provider)[ \t]*=[ \t]*/, "", val)
              sub(/[ \t]*(#.*)?$/, "", val)
              if (val != "\"OpenAI\"" && val != "'\''OpenAI'\''") {
                found_non_openai = 1
              }
            }
          }
          scan_pre(line)
        }
        END { print found_non_openai }
      ' "$src_file")" || return 1
    fi

    local strip_catalog="0"
    if [ "$mode" = "write" ]; then
      strip_catalog="1"
    fi

    OUT_TOP="$out_top" OUT_SEC="$out_sections" PRESERVE_MODEL="$preserve_user_model" STRIP_CATALOG="$strip_catalog" OUT_CATALOG_FLAG="$out_catalog_flag" LC_ALL=C awk '
      function parse_table_header(line, out_parts,    i, n, ch, is_arr, in_dq1, in_sq1, esc, content_len, rest, seg, seg_count) {
        n = length(line)
        i = 1
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == "\t")) i++
        if (i > n || substr(line, i, 1) != "[") return 0
        is_arr = 0
        if (i + 1 <= n && substr(line, i + 1, 1) == "[") {
          is_arr = 1
          i += 2
        } else {
          i += 1
        }
        in_dq1 = 0; in_sq1 = 0; esc = 0; content_len = 0; seg = ""; seg_count = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          if (in_dq1) {
            content_len++
            if (esc) { seg = seg ch; esc = 0 }
            else if (ch == "\\") { esc = 1 }
            else if (ch == "\"") { in_dq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (in_sq1) {
            content_len++
            if (ch == "'\''") { in_sq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (ch == "\"") { in_dq1 = 1; content_len++; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; content_len++; i++; continue }
          if (ch == "#" || ch == "[") return 0
          if (ch == " " || ch == "\t") { i++; continue }
          if (ch == ".") {
            seg_count++
            out_parts[seg_count] = seg
            seg = ""
            content_len++
            i++; continue
          }
          if (ch == "]") {
            if (content_len == 0) return 0
            if (is_arr) {
              if (i + 1 > n || substr(line, i + 1, 1) != "]") return 0
              rest = substr(line, i + 2)
            } else {
              rest = substr(line, i + 1)
            }
            if (!(rest ~ /^[ \t]*(#.*)?$/)) return 0
            seg_count++
            out_parts[seg_count] = seg
            out_parts["is_arr"] = is_arr
            return seg_count
          }
          content_len++
          seg = seg ch
          i++
        }
        return 0
      }

      # Parse top-level key path before `=`, handling bare, quoted, and dotted keys (R2-080)
      function parse_key_path(line, out_parts,    i, n, ch, in_dq1, in_sq1, esc, seg, seg_count, saw_char) {
        n = length(line)
        i = 1
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == "\t")) i++
        if (i > n || substr(line, i, 1) == "#" || substr(line, i, 1) == "[") return 0
        in_dq1 = 0; in_sq1 = 0; esc = 0; seg = ""; seg_count = 0; saw_char = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          if (in_dq1) {
            saw_char = 1
            if (esc) { seg = seg ch; esc = 0 }
            else if (ch == "\\") { esc = 1 }
            else if (ch == "\"") { in_dq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (in_sq1) {
            saw_char = 1
            if (ch == "'\''") { in_sq1 = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (ch == "\"") { in_dq1 = 1; saw_char = 1; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; saw_char = 1; i++; continue }
          if (ch == " " || ch == "\t") { i++; continue }
          if (ch == ".") {
            if (!saw_char) return 0
            seg_count++; out_parts[seg_count] = seg; seg = ""; saw_char = 0
            i++; continue
          }
          if (ch == "=") {
            if (!saw_char) return 0
            seg_count++; out_parts[seg_count] = seg
            return seg_count
          }
          if (ch == "#") return 0
          saw_char = 1
          seg = seg ch
          i++
        }
        return 0
      }

      function is_apicloud_openai_table(parts, count) {
        # Match both [model_providers.OpenAI*] and [[model_providers.OpenAI*]] (R2-154)
        if (count >= 2 && parts[1] == "model_providers" && parts[2] == "OpenAI") return 1
        return 0
      }

      function is_managed_top_key(kparts, kcnt, preserve_model, strip_catalog) {
        if (kcnt == 1) {
          if (preserve_model == "0" && (kparts[1] == "model_provider" || kparts[1] == "model" || kparts[1] == "model_reasoning_effort")) {
            return 1
          }
          if (strip_catalog == "1" && kparts[1] == "model_catalog_json") {
            removed_catalog = 1
            return 1
          }
        }
        if (kcnt >= 2 && kparts[1] == "model_providers" && kparts[2] == "OpenAI") {
          return 1
        }
        return 0
      }

      function scan_toml_line(line,    i, n, ch, tri, in_sq1, in_dq1, esc, qrun, close_cnt) {
        # Always track multiline strings, bracket_depth, and brace_depth even inside sections (R2-080)
        n = length(line)
        i = 1
        in_sq1 = 0; in_dq1 = 0; esc = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          tri = (i + 2 <= n) ? substr(line, i, 3) : ""

          if (in_dq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (tri == "\"\"\"") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "\"") qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_dq = 0
              i += close_cnt
              continue
            }
            i++; continue
          }
          if (in_sq) {
            if (tri == "'\'''\'''\''") {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == "'\''") qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_sq = 0
              i += close_cnt
              continue
            }
            i++; continue
          }
          if (in_dq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (ch == "\"") { in_dq1 = 0 }
            i++; continue
          }
          if (in_sq1) {
            if (ch == "'\''") { in_sq1 = 0 }
            i++; continue
          }

          if (ch == "#") break
          if (tri == "\"\"\"") { in_dq = 1; i += 3; continue }
          if (tri == "'\'''\'''\''") { in_sq = 1; i += 3; continue }
          if (ch == "\"") { in_dq1 = 1; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; i++; continue }

          if (ch == "[") bracket_depth++
          else if (ch == "]" && bracket_depth > 0) bracket_depth--
          else if (ch == "{") brace_depth++
          else if (ch == "}" && brace_depth > 0) brace_depth--
          i++
        }
      }

      BEGIN {
        top_file = ENVIRON["OUT_TOP"]
        sec_file = ENVIRON["OUT_SEC"]
        preserve_model = ENVIRON["PRESERVE_MODEL"]
        strip_catalog = ENVIRON["STRIP_CATALOG"]
        out_catalog_flag = ENVIRON["OUT_CATALOG_FLAG"]
        removed_catalog = 0
        in_section = 0
        skip_openai = 0
        skip_managed_value = 0
        in_dq = 0
        in_sq = 0
        bracket_depth = 0
        brace_depth = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        in_multiline = (in_dq || in_sq)

        # If currently skipping a multiline managed top-level key value, consume until closed (R2-080)
        if (skip_managed_value) {
          scan_toml_line(line)
          if (!in_dq && !in_sq && bracket_depth == 0 && brace_depth == 0) {
            skip_managed_value = 0
          }
          next
        }

        if (!in_multiline && bracket_depth == 0 && brace_depth == 0) {
          delete hdr_parts
          hdr_cnt = parse_table_header(line, hdr_parts)
          if (hdr_cnt > 0) {
            in_section = 1
            if (is_apicloud_openai_table(hdr_parts, hdr_cnt)) {
              skip_openai = 1
            } else {
              skip_openai = 0
            }
            if (skip_openai == 0) {
              print line >> sec_file
            }
            next
          }
        }

        if (skip_openai == 0) {
          if (in_section == 0) {
            is_managed_comment = (line ~ /^# Managed by APICloud \([^)]*\)[ \t]*$/)
            delete key_parts
            kcnt = 0
            if (!in_multiline && bracket_depth == 0 && brace_depth == 0) {
              kcnt = parse_key_path(line, key_parts)
            }
            is_managed_key = (kcnt > 0 && is_managed_top_key(key_parts, kcnt, preserve_model, strip_catalog))
            if (!in_multiline && bracket_depth == 0 && brace_depth == 0 && (is_managed_comment || is_managed_key)) {
              scan_toml_line(line)
              if (in_dq || in_sq || bracket_depth > 0 || brace_depth > 0) {
                skip_managed_value = 1
              }
              next
            } else {
              print line >> top_file
            }
          } else {
            print line >> sec_file
          }
        }

        scan_toml_line(line)
      }
      END {
        if (in_dq || in_sq || bracket_depth != 0 || brace_depth != 0) {
          exit 2
        }
        if (removed_catalog == 1 && out_catalog_flag != "") {
          print "1" > out_catalog_flag
        }
      }
    ' "$src_file"
  }

  # Non-destructively merge APICloud top-level keys & [model_providers.OpenAI] section,
  # preserving all user-defined sections ([mcp_servers.*], [profiles.*], [projects.*], multiline strings, etc.).
  write_apicloud_config() {
    local model="$1"
    local api_key="$2"
    local escaped_key
    escaped_key="$(toml_escape "$api_key")"

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")" || return 1
    validate_writable_target "$target_file" || return 1

    local target_dir
    target_dir="$(dirname "$target_file")"
    if ! mkdir -p "$target_dir"; then
      err "无法创建目标配置目录: ${target_dir}"
      return 1
    fi
    chmod 700 "$target_dir" 2>/dev/null || true

    backup_existing_config || return 1

    local tmp_file tmp_top tmp_sec tmp_raw tmp_cat_flag
    tmp_file="$(mktemp "${target_dir}/.config.toml.apicloud.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_file"
    tmp_top="$(mktemp "${target_dir}/.config.toml.top.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_top"
    tmp_sec="$(mktemp "${target_dir}/.config.toml.sec.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_sec"
    tmp_raw="$(mktemp "${target_dir}/.config.toml.raw.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_raw"
    tmp_cat_flag="$(mktemp "${target_dir}/.config.toml.cat.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_cat_flag"

    if ! strip_apicloud_toml "$CONFIG_FILE" "$tmp_top" "$tmp_sec" "write" "$tmp_cat_flag"; then
      err "现有配置文件 ${CONFIG_FILE} 存在未闭合的多行字符串或括号（TOML 语法损坏），已中止以防误删配置。"
      return 1
    fi

    local clean_origin
    clean_origin="$APICLOUD_ORIGIN"
    while [ "${clean_origin%/}" != "$clean_origin" ]; do
      clean_origin="${clean_origin%/}"
    done

    {
      printf '# Managed by APICloud (%s)\n' "$APICLOUD_ORIGIN"
      printf 'model_provider = "OpenAI"\n'
      printf 'model = "%s"\n' "$model"
      printf 'model_reasoning_effort = "high"\n'
      if [ -s "$tmp_top" ]; then
        cat "$tmp_top"
      fi
      printf '\n[model_providers.OpenAI]\n'
      printf 'base_url = "%s"\n' "$APICLOUD_BASE_URL"
      printf 'experimental_bearer_token = "%s"\n' "$escaped_key"
      printf 'model_catalog_url = "%s/backend-api/codex/models"\n' "$clean_origin"
      printf 'name = "OpenAI"\n'
      printf 'requires_openai_auth = false\n'
      printf 'wire_api = "responses"\n'
      if [ -s "$tmp_sec" ]; then
        printf '\n'
        cat "$tmp_sec"
      fi
    } > "$tmp_raw" || { err "写入临时配置失败"; return 1; }

    normalize_blank_lines "$tmp_raw" "$tmp_file" || { err "规范化配置空行失败"; return 1; }

    if ! validate_toml_syntax "$tmp_file"; then
      err "生成的 TOML 语法校验未通过，已自动取消写入以保护原配置。"
      return 1
    fi

    if ! chmod 600 "$tmp_file" 2>/dev/null; then
      warn "设置临时文件权限 600 失败，请检查文件系统权限。"
    fi
    if ! mv "$tmp_file" "$target_file"; then
      err "原子替换配置文件失败: ${target_file}"
      return 1
    fi
    chmod 600 "$target_file" 2>/dev/null || true
    ok "已无损合并写入 ${CONFIG_FILE} (model = ${model}，其余配置段已完整保留)"
    if [ -s "$tmp_cat_flag" ]; then
      warn "检测到旧配置包含顶层 model_catalog_json（本地静态模型表），会覆盖 APICloud 实时目录导致新模型显示为 Custom，已自动移除（原配置已备份至 ${LAST_TS_BACKUP:-$BACKUP_FILE}）。"
    fi
    if [ -f "${CODEX_DIR}/models.json" ]; then
      info "提示：检测到本地旧文件 ${CODEX_DIR}/models.json，当前已启用 APICloud 实时目录，该文件已不再生效（保留未删除）。"
    fi
    return 0
  }

  validate_connection() {
    local api_key="$1"
    if ! command -v curl >/dev/null 2>&1; then
      warn "未找到 curl，跳过在线连通性检测。"
      return 0
    fi
    info "正在验证 ${APICLOUD_BASE_URL}/models 连通性与 API Key 有效性..."
    local safe_key
    if ! safe_key="$(printf '%s\n' "$api_key" | sanitize_api_key)"; then
      warn "API Key 含异常字符，跳过在线探测。"
      return 0
    fi
    local escaped_header_key
    escaped_header_key="$(toml_escape "$safe_key")"

    local probe_body
    probe_body="$(mktemp "${TMPDIR:-/tmp}/apicloud-probe.XXXXXX")" || { warn "无法创建探测临时文件"; return 0; }
    register_temp_file "$probe_body"

    local curl_args=(-sS -o "$probe_body" -w '%{http_code}|%{content_type}' --connect-timeout 6 --max-time 12 --config -)
    if [ "${APICLOUD_NO_PROXY:-0}" = "1" ]; then
      curl_args=(--noproxy '*' "${curl_args[@]}")
    fi

    # Pass Authorization header via stdin (--config -) so the API key never appears in `ps` output.
    local probe_meta=""
    probe_meta="$(printf 'header = "Authorization: Bearer %s"\nheader = "User-Agent: codex_cli_rs/0.1.0"\nheader = "originator: codex_cli_rs"\n' "$escaped_header_key" \
      | curl "${curl_args[@]}" "${APICLOUD_BASE_URL}/models" 2>/dev/null)" || true

    local http_code="${probe_meta%%|*}"
    local content_type="${probe_meta#*|}"
    [ -z "$http_code" ] && http_code="000"

    if [ "$http_code" = "200" ]; then
      # Verify JSON Content-Type and model catalog payload so 200 HTML portal pages never false-pass (R2-155)
      if printf '%s' "$content_type" | grep -qi 'json' && grep -qE '"(models|data)"' "$probe_body" 2>/dev/null; then
        ok "连通性校验通过 (HTTP 200 JSON)，现在可直接运行 codex 开始使用。"
      else
        warn "网关返回 HTTP 200 但响应非预期模型 JSON（Content-Type: ${content_type:-unknown}），请检查网关 URL 或代理/认证门户。"
      fi
    elif [ "$http_code" = "401" ]; then
      warn "认证校验返回 HTTP 401：API Key 无效或已吊销，请重新运行脚本并输入在 APICloud 新创建的 sk- 密钥。"
    elif [ "$http_code" = "403" ]; then
      warn "权限校验返回 HTTP 403：账号/团队状态异常或路由池无权限，请登录 Web 控制台检查。"
    elif [ "$http_code" = "429" ]; then
      warn "连通性校验触发限流 (HTTP 429)：请稍后重试，配置已保存。"
    elif [ "$http_code" = "301" ] || [ "$http_code" = "302" ] || [ "$http_code" = "307" ] || [ "$http_code" = "308" ]; then
      warn "连通性检测被重定向 (HTTP ${http_code})：请确认网关地址是否为最终 HTTPS 入口（配置已保存）。"
    else
      warn "连通性检测返回 HTTP ${http_code}（配置已保存；若需绕过系统代理可设置 APICLOUD_NO_PROXY=1 重试）。"
    fi
  }

  # Reverse non-destructive merge: removes only APICloud-managed top-level keys & [model_providers.OpenAI],
  # preserving any MCP servers, profiles, or project settings added before OR after initial setup.
  restore_default_config() {
    if [ ! -e "$CONFIG_FILE" ] && [ ! -L "$CONFIG_FILE" ]; then
      info "当前无 ${CONFIG_FILE}，已是默认配置。"
      return 0
    fi

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")" || return 1
    validate_writable_target "$target_file" || return 1

    local target_dir
    target_dir="$(dirname "$target_file")"
    backup_existing_config || return 1

    local tmp_file tmp_top tmp_sec tmp_raw
    tmp_file="$(mktemp "${target_dir}/.config.toml.restore.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_file"
    tmp_top="$(mktemp "${target_dir}/.config.toml.rtop.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_top"
    tmp_sec="$(mktemp "${target_dir}/.config.toml.rsec.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_sec"
    tmp_raw="$(mktemp "${target_dir}/.config.toml.rraw.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_raw"

    if ! strip_apicloud_toml "$CONFIG_FILE" "$tmp_top" "$tmp_sec" "restore"; then
      err "现有配置文件 ${CONFIG_FILE} 存在未闭合的多行字符串或括号（TOML 语法损坏），未修改原文件。"
      return 1
    fi

    {
      if [ -s "$tmp_top" ]; then
        cat "$tmp_top"
      fi
      if [ -s "$tmp_sec" ]; then
        if [ -s "$tmp_top" ]; then
          printf '\n'
        fi
        cat "$tmp_sec"
      fi
    } > "$tmp_raw" || { err "写入恢复临时文件失败"; return 1; }

    normalize_blank_lines "$tmp_raw" "$tmp_file" || { err "规范化恢复配置失败"; return 1; }

    # When no user content remains: preserve dotfiles symlink by truncating target_file instead of unlinking symlink (R2-084)
    if [ -z "$(tr -d '[:space:]' < "$tmp_file")" ]; then
      if [ -L "$CONFIG_FILE" ]; then
        if ! : > "$target_file"; then
          err "清空符号链接目标文件失败: ${target_file}"
          return 1
        fi
        chmod 600 "$target_file" 2>/dev/null || true
      else
        if ! rm -f "$target_file"; then
          err "移除空配置文件失败: ${target_file}"
          return 1
        fi
      fi
      ok "已移除 APICloud 配置，恢复 Codex 默认设置（备份保留于 ${LAST_TS_BACKUP}）。"
      return 0
    fi

    if ! validate_toml_syntax "$tmp_file"; then
      err "移除 APICloud 配置后 TOML 校验未通过，未修改原文件（备份位于 ${LAST_TS_BACKUP}）。"
      return 1
    fi

    chmod 600 "$tmp_file" 2>/dev/null || true
    if ! mv "$tmp_file" "$target_file"; then
      err "原子写回恢复配置失败: ${target_file}"
      return 1
    fi
    chmod 600 "$target_file" 2>/dev/null || true
    ok "已移除 APICloud 配置并完整保留其余用户配置段（MCP / profiles / projects 等）。"
  }

  print_menu() {
    printf "\n%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "%b  Codex APICloud 一键配置工具%b\n" "$C_BOLD" "$C_RESET"
    printf "  %b网关地址: %s%b\n" "$C_DIM" "$APICLOUD_BASE_URL" "$C_RESET"
    printf "%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "  %b1)%b gpt-6.3-astra       %b(默认推荐 · 旗舰推理)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b2)%b gpt-6.2-astra       %b(高精度代码与架构)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b3)%b gpt-6.2-sol         %b(均衡主力)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b4)%b gpt-6.1-sol         %b(快速开发)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b5)%b gpt-6-luna          %b(轻量高速)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b6)%b gpt-5.4             %b(经典稳定)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b7)%b gpt-5.3-codex-spark %b(极速补全)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b8)%b 恢复默认配置        %b(仅移除 APICloud 配置，保留其余配置)%b\n" "$C_YELLOW" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %bq)%b 退出\n" "$C_DIM" "$C_RESET"
    printf "\n"
  }

  SELECTED_KEY=""
  SELECTED_MODEL=""
  print_menu

  # Loop menu prompt on invalid input with whitespace/CR trimming (R2-116)
  while true; do
    CHOICE=""
    if ! read_tty "请选择菜单项 [1-8, 默认 1]: " CHOICE; then
      exit 1
    fi
    CHOICE="$(trim_input "$CHOICE")"
    CHOICE="${CHOICE:-1}"

    case "$CHOICE" in
      1) SELECTED_MODEL="gpt-6.3-astra"; break ;;
      2) SELECTED_MODEL="gpt-6.2-astra"; break ;;
      3) SELECTED_MODEL="gpt-6.2-sol"; break ;;
      4) SELECTED_MODEL="gpt-6.1-sol"; break ;;
      5) SELECTED_MODEL="gpt-6-luna"; break ;;
      6) SELECTED_MODEL="gpt-5.4"; break ;;
      7) SELECTED_MODEL="gpt-5.3-codex-spark"; break ;;
      8)
        restore_default_config
        exit $?
        ;;
      q|Q|0)
        info "已取消。"
        exit 0
        ;;
      *)
        warn "无效选项: ${CHOICE}（请输入 1-8 或 q）。"
        ;;
    esac
  done

  if ! confirm_transport_security; then
    exit 1
  fi

  if ! prompt_api_key; then
    exit 1
  fi

  if ! write_apicloud_config "$SELECTED_MODEL" "$SELECTED_KEY"; then
    exit 1
  fi
  validate_connection "$SELECTED_KEY"
  exit 0
}
