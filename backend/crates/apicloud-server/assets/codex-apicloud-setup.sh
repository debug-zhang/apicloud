#!/usr/bin/env bash
# Codex APICloud Setup — non-destructive configuration manager (macOS / Linux)
#
# Run:  bash <(curl --noproxy '*' -fsSL __APICLOUD_ORIGIN__/codex-apicloud-setup.sh)
#
# After launch, pick a menu item:
#   1..7 = switch to an APICloud model   8 = remove APICloud config (preserves all other sections)
#
# Preserves existing mcp_servers, profiles, projects, multiline strings, and other sections in ~/.codex/config.toml.
# Compatible with macOS bash 3.2+, BSD awk, and Linux.

set -uo pipefail

# The whole script is wrapped in { }: bash reads the entire file before executing,
# which avoids curl exiting with (23) write errors when the user hits Ctrl+C
# in the bash <(curl ...) scenario.
{
  APICLOUD_ORIGIN="__APICLOUD_ORIGIN__"
  APICLOUD_BASE_URL="__APICLOUD_BASE_URL__"
  CODEX_DIR="${HOME}/.codex"
  CONFIG_FILE="${CODEX_DIR}/config.toml"
  BACKUP_FILE="${CODEX_DIR}/config.toml.apicloud.bak"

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

  # Read secret input silently without echoing to terminal (macOS bash 3.2 & Linux safe; no `read -rs`)
  read_tty_secret() {
    local prompt="$1"
    local var_name="$2"
    local input_val=""
    if has_usable_tty; then
      printf "%s" "$prompt" > /dev/tty
      stty -echo < /dev/tty 2>/dev/null || true
      IFS= read -r input_val < /dev/tty || {
        stty echo < /dev/tty 2>/dev/null || true
        printf "\n" > /dev/tty
        return 1
      }
      stty echo < /dev/tty 2>/dev/null || true
      printf "\n" > /dev/tty
    else
      printf "%s" "$prompt"
      if [ -t 0 ]; then
        stty -echo 2>/dev/null || true
        IFS= read -r input_val || {
          stty echo 2>/dev/null || true
          printf "\n"
          return 1
        }
        stty echo 2>/dev/null || true
      else
        IFS= read -r input_val || return 1
      fi
      printf "\n"
    fi
    printf -v "$var_name" '%s' "$input_val"
  }

  # Resolve symlink destination so atomic `mv` preserves user dotfiles symlinks (F-052)
  resolve_config_target() {
    local path="$1"
    if [ ! -L "$path" ]; then
      printf '%s' "$path"
      return 0
    fi
    if command -v python3 >/dev/null 2>&1; then
      python3 - "$path" <<'PY' 2>/dev/null && return 0
import os, sys
print(os.path.realpath(sys.argv[1]), end="")
PY
    fi
    local cur="$path"
    local depth=0
    while [ -L "$cur" ] && [ "$depth" -lt 16 ]; do
      local target
      target="$(readlink "$cur" 2>/dev/null || true)"
      [ -z "$target" ] && break
      case "$target" in
        /*) cur="$target" ;;
        *)  cur="$(dirname "$cur")/$target" ;;
      esac
      depth=$((depth + 1))
    done
    printf '%s' "$cur"
  }

  # Sanitize API key: take first non-empty line, strip CR/LF/control chars & surrounding whitespace (F-023)
  sanitize_api_key() {
    awk '
      {
        gsub(/\r/, "")
        sub(/^[ \t]+/, "")
        sub(/[ \t]+$/, "")
        if (length($0) > 0) {
          # Strip remaining ASCII control chars (0x00-0x1F, 0x7F)
          out = ""
          n = length($0)
          for (i = 1; i <= n; i++) {
            ch = substr($0, i, 1)
            if (ch >= " " && ch != "\177") out = out ch
          }
          printf "%s", out
          exit 0
        }
      }
    '
  }

  # Extract existing bearer token STRICTLY inside [model_providers.OpenAI] (F-051)
  detect_existing_key() {
    if [ ! -f "$CONFIG_FILE" ]; then
      return 0
    fi
    awk '
      function normalize_header_key(line,    i, n, ch, in_dq, in_sq, esc, seg, seg_count, parts) {
        n = length(line)
        i = 1
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == "\t")) i++
        if (i > n || substr(line, i, 1) != "[") return ""
        i++
        if (i <= n && substr(line, i, 1) == "[") return ""
        in_dq = 0; in_sq = 0; esc = 0; seg = ""; seg_count = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          if (in_dq) {
            if (esc) { seg = seg ch; esc = 0 }
            else if (ch == "\\") { esc = 1 }
            else if (ch == "\"") { in_dq = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (in_sq) {
            if (ch == "'\''") { in_sq = 0 }
            else { seg = seg ch }
            i++; continue
          }
          if (ch == "\"") { in_dq = 1; i++; continue }
          if (ch == "'\''") { in_sq = 1; i++; continue }
          if (ch == ".") {
            gsub(/^[ \t]+|[ \t]+$/, "", seg)
            seg_count++; parts[seg_count] = seg; seg = ""
            i++; continue
          }
          if (ch == "]") {
            gsub(/^[ \t]+|[ \t]+$/, "", seg)
            seg_count++; parts[seg_count] = seg
            if (seg_count == 2 && parts[1] == "model_providers" && parts[2] == "OpenAI") return "OPENAI"
            return "OTHER"
          }
          seg = seg ch
          i++
        }
        return ""
      }
      BEGIN { in_openai = 0 }
      {
        h = normalize_header_key($0)
        if (h == "OPENAI") { in_openai = 1; next }
        if (h == "OTHER") { in_openai = 0; next }
        if (in_openai && $0 ~ /^[[:space:]]*experimental_bearer_token[[:space:]]*=[[:space:]]*"/) {
          val = $0
          sub(/^[[:space:]]*experimental_bearer_token[[:space:]]*=[[:space:]]*"/, "", val)
          # Parse up to unescaped closing quote
          out = ""; esc = 0; n = length(val)
          for (i = 1; i <= n; i++) {
            ch = substr(val, i, 1)
            if (esc) {
              if (ch == "n") out = out ""
              else if (ch == "r") out = out ""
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
      }
    ' "$CONFIG_FILE"
  }

  # Escape a string for safe inclusion inside TOML double quotes & curl --config double quotes (F-023)
  toml_escape() {
    awk '
      BEGIN { first = 1 }
      {
        gsub(/\r/, "")
        gsub(/\\/, "\\\\")
        gsub(/"/, "\\\"")
        gsub(/\t/, "\\t")
        if (!first) printf "\\n"
        printf "%s", $0
        first = 0
      }
    ' <<EOF
$1
EOF
  }

  prompt_api_key() {
    local existing_key=""
    if [ -n "${APICLOUD_API_KEY:-}" ]; then
      SELECTED_KEY="$(printf '%s\n' "$APICLOUD_API_KEY" | sanitize_api_key)"
      if [ -z "$SELECTED_KEY" ]; then
        err "环境变量 APICLOUD_API_KEY 内容无效或为空。"
        return 1
      fi
      ok "已从环境变量 APICLOUD_API_KEY 读取密钥 (${SELECTED_KEY:0:8}...)"
      return 0
    fi

    existing_key="$(detect_existing_key || true)"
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

    SELECTED_KEY="$(printf '%s\n' "$SELECTED_KEY" | sanitize_api_key)"
    if [ -z "$SELECTED_KEY" ]; then
      err "API Key 不能为空。"
      return 1
    fi
    return 0
  }

  LAST_TS_BACKUP=""
  backup_existing_config() {
    mkdir -p "$CODEX_DIR"
    LAST_TS_BACKUP=""
    if [ -f "$CONFIG_FILE" ]; then
      if [ ! -f "$BACKUP_FILE" ]; then
        cp "$CONFIG_FILE" "$BACKUP_FILE"
        chmod 600 "$BACKUP_FILE" 2>/dev/null || true
        info "已保存首次配置备份至 ${BACKUP_FILE}"
      fi
      LAST_TS_BACKUP="${CODEX_DIR}/config.toml.apicloud.$(date +%Y%m%d-%H%M%S).bak"
      cp "$CONFIG_FILE" "$LAST_TS_BACKUP"
      chmod 600 "$LAST_TS_BACKUP" 2>/dev/null || true
      info "已备份当前配置至 ${LAST_TS_BACKUP}"

      # UX-16: rotate timestamped backups, keeping only the 5 most recent
      local idx=0
      local bfile=""
      for bfile in $(ls -1t "${CODEX_DIR}"/config.toml.apicloud.*.bak 2>/dev/null || true); do
        idx=$((idx + 1))
        if [ "$idx" -gt 5 ]; then
          rm -f "$bfile" 2>/dev/null || true
        fi
      done
    fi
  }

  # Validate TOML syntax using python3 tomllib when available (Python 3.11+).
  validate_toml_syntax() {
    local target="$1"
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

  # Collapse leading/trailing blank lines and collapse 2+ consecutive blank lines into 1 (UX-06)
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

  # Multiline-string-aware TOML splitter (BSD awk & GNU awk compatible):
  # Splits CONFIG_FILE into:
  #   out_top      = preserved top-level lines
  #   out_sections = preserved [sections] (excluding [model_providers.OpenAI] and all subtables)
  # mode = "write"   -> always strips APICloud-managed top-level model_provider/model/model_reasoning_effort
  # mode = "restore" -> preserves user top-level model_provider/model if model_provider is NOT "OpenAI" (F-035)
  strip_apicloud_toml() {
    local src_file="$1"
    local out_top="$2"
    local out_sections="$3"
    local mode="${4:-write}"
    : > "$out_top"
    : > "$out_sections"
    if [ ! -f "$src_file" ]; then
      return 0
    fi

    # Pre-scan in restore mode: check if top-level defines a non-OpenAI model_provider
    local preserve_user_model="0"
    if [ "$mode" = "restore" ]; then
      preserve_user_model="$(awk '
        BEGIN { in_sec = 0; found_non_openai = 0 }
        /^[[:space:]]*\[/ { in_sec = 1 }
        !in_sec && /^[[:space:]]*model_provider[[:space:]]*=/ {
          val = $0
          sub(/^[[:space:]]*model_provider[[:space:]]*=[[:space:]]*/, "", val)
          sub(/[[:space:]]*(#.*)?$/, "", val)
          if (val != "\"OpenAI\"" && val != "'\''OpenAI'\''") {
            found_non_openai = 1
          }
        }
        END { print found_non_openai }
      ' "$src_file")"
    fi

    awk -v top_file="$out_top" -v sec_file="$out_sections" -v preserve_model="$preserve_user_model" '
      function parse_table_header(line, out_parts,    i, n, ch, is_arr, in_dq1, in_sq1, esc, content_len, rest, seg, seg_count, had_quote) {
        # Character-level TOML table header parser:
        # Supports quoted keys containing `[`, `]`, `.`, e.g. `[projects."/app/[slug]"]`,
        # `[model_providers."OpenAI"]`, `["model_providers".OpenAI."sub[1]"]`, and `[[array.table]]`.
        # Returns segment count (> 0) if valid header, 0 otherwise.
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
        in_dq1 = 0
        in_sq1 = 0
        esc = 0
        content_len = 0
        seg = ""
        seg_count = 0
        had_quote = 0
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
          if (ch == "\"") { in_dq1 = 1; had_quote = 1; content_len++; i++; continue }
          if (ch == "'\''") { in_sq1 = 1; had_quote = 1; content_len++; i++; continue }
          if (ch == "#") return 0
          if (ch == "[") return 0
          if (ch == ".") {
            if (!had_quote) gsub(/^[ \t]+|[ \t]+$/, "", seg)
            seg_count++
            out_parts[seg_count] = seg
            seg = ""
            had_quote = 0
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
            if (!(rest ~ /^[[:space:]]*(#.*)?$/)) return 0
            if (!had_quote) gsub(/^[ \t]+|[ \t]+$/, "", seg)
            seg_count++
            out_parts[seg_count] = seg
            out_parts["is_arr"] = is_arr
            return seg_count
          }
          if (ch != " " && ch != "\t") content_len++
          seg = seg ch
          i++
        }
        return 0
      }

      function is_apicloud_openai_table(parts, count) {
        if (parts["is_arr"] == 1) return 0
        if (count >= 2 && parts[1] == "model_providers" && parts[2] == "OpenAI") return 1
        return 0
      }

      function scan_toml_line(line, track_brackets,    i, n, ch, tri, in_sq1, in_dq1, esc, qrun, close_cnt) {
        # Single-pass TOML 1.0 lexical scanner:
        # Correctly handles 4-quote ("""") and 5-quote (""""") closings on multiline strings (F-034),
        # escaped quotes inside """, # comments, single-line strings, and top-level bracket_depth.
        n = length(line)
        i = 1
        in_sq1 = 0
        in_dq1 = 0
        esc = 0
        while (i <= n) {
          ch = substr(line, i, 1)
          tri = (i + 2 <= n) ? substr(line, i, 3) : ""

          if (in_dq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == "\\") { esc = 1; i++; continue }
            if (tri == "\"\"\"") {
              # Count consecutive double quotes (TOML allows 3, 4, or 5 quotes to close """)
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

          if (track_brackets) {
            if (ch == "[") bracket_depth++
            else if (ch == "]" && bracket_depth > 0) bracket_depth--
          }
          i++
        }
      }

      BEGIN {
        in_section = 0
        skip_openai = 0
        in_dq = 0
        in_sq = 0
        bracket_depth = 0
      }
      {
        line = $0
        in_multiline = (in_dq || in_sq)

        if (!in_multiline && bracket_depth == 0) {
          delete hdr_parts
          hdr_cnt = parse_table_header(line, hdr_parts)
          if (hdr_cnt > 0) {
            in_section = 1
            if (is_apicloud_openai_table(hdr_parts, hdr_cnt)) {
              skip_openai = 1
            } else {
              skip_openai = 0
            }
            scan_toml_line(line, 0)
            if (skip_openai == 1) next
          }
        }

        if (skip_openai == 0) {
          if (in_section == 0) {
            is_managed_comment = (line ~ /^# Managed by APICloud \([^)]*\)[[:space:]]*$/)
            is_managed_key = (preserve_model == "0" && line ~ /^[[:space:]]*(model_provider|model|model_reasoning_effort)[[:space:]]*=/)
            if (!in_multiline && bracket_depth == 0 && (is_managed_comment || is_managed_key)) {
              # strip APICloud-managed header/key
            } else {
              print line >> top_file
            }
          } else {
            print line >> sec_file
          }
        }

        scan_toml_line(line, in_section == 0)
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

    backup_existing_config

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")"
    local target_dir
    target_dir="$(dirname "$target_file")"
    mkdir -p "$target_dir"

    local tmp_file="${target_file}.tmp.$$"
    strip_apicloud_toml "$CONFIG_FILE" "${tmp_file}.top" "${tmp_file}.sections" "write"

    {
      printf '# Managed by APICloud (%s)\n' "$APICLOUD_ORIGIN"
      printf 'model_provider = "OpenAI"\n'
      printf 'model = "%s"\n' "$model"
      printf 'model_reasoning_effort = "high"\n'
      if [ -s "${tmp_file}.top" ]; then
        cat "${tmp_file}.top"
      fi
      printf '\n[model_providers.OpenAI]\n'
      printf 'base_url = "%s"\n' "$APICLOUD_BASE_URL"
      printf 'experimental_bearer_token = "%s"\n' "$escaped_key"
      printf 'model_catalog_url = "%s/models"\n' "$APICLOUD_BASE_URL"
      printf 'name = "OpenAI"\n'
      printf 'requires_openai_auth = false\n'
      printf 'wire_api = "responses"\n'
      if [ -s "${tmp_file}.sections" ]; then
        printf '\n'
        cat "${tmp_file}.sections"
      fi
    } > "${tmp_file}.raw"

    normalize_blank_lines "${tmp_file}.raw" "$tmp_file"
    rm -f "${tmp_file}.raw"

    if ! validate_toml_syntax "$tmp_file"; then
      err "生成的 TOML 语法校验未通过，已自动取消写入以保护原配置。"
      rm -f "$tmp_file" "${tmp_file}.top" "${tmp_file}.sections"
      return 1
    fi

    mv "$tmp_file" "$target_file"
    rm -f "${tmp_file}.top" "${tmp_file}.sections"
    chmod 600 "$target_file" 2>/dev/null || true
    ok "已无损合并写入 ${CONFIG_FILE} (model = ${model}，其余配置段已完整保留)"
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
    safe_key="$(printf '%s\n' "$api_key" | sanitize_api_key)"
    local escaped_header_key
    escaped_header_key="$(toml_escape "$safe_key")"
    # Pass Authorization header via stdin (--config -) so the API key never appears in `ps` output.
    # Use official codex_cli_rs User-Agent & originator so strict client gate admits the health probe.
    local http_code
    http_code="$(printf 'header = "Authorization: Bearer %s"\nheader = "User-Agent: codex_cli_rs/0.1.0"\nheader = "originator: codex_cli_rs"\n' "$escaped_header_key" \
      | curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' \
        --connect-timeout 6 --max-time 12 \
        --config - \
        "${APICLOUD_BASE_URL}/models" 2>/dev/null || echo "000")"

    if [ "$http_code" = "200" ]; then
      ok "连通性校验通过 (HTTP 200)，现在可直接运行 codex 开始使用。"
    elif [ "$http_code" = "401" ]; then
      warn "认证校验返回 HTTP 401：API Key 无效或已吊销，请重新运行脚本并输入在 APICloud 新创建的 sk- 密钥。"
    elif [ "$http_code" = "403" ]; then
      warn "权限校验返回 HTTP 403：账号/团队状态异常或路由池无权限，请登录 Web 控制台检查。"
    else
      warn "连通性检测返回 HTTP ${http_code}（配置已保存，如网络受限请检查代理设置）。"
    fi
  }

  # Reverse non-destructive merge: removes only APICloud-managed top-level keys & [model_providers.OpenAI],
  # preserving any MCP servers, profiles, or project settings added before OR after initial setup.
  restore_default_config() {
    if [ ! -f "$CONFIG_FILE" ]; then
      info "当前无 ${CONFIG_FILE}，已是默认配置。"
      return 0
    fi

    backup_existing_config

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")"
    local tmp_file="${target_file}.restore.$$"
    strip_apicloud_toml "$CONFIG_FILE" "${tmp_file}.top" "${tmp_file}.sections" "restore"

    {
      if [ -s "${tmp_file}.top" ]; then
        cat "${tmp_file}.top"
      fi
      if [ -s "${tmp_file}.sections" ]; then
        if [ -s "${tmp_file}.top" ]; then
          printf '\n'
        fi
        cat "${tmp_file}.sections"
      fi
    } > "${tmp_file}.raw"

    normalize_blank_lines "${tmp_file}.raw" "$tmp_file"
    rm -f "${tmp_file}.raw"

    # Trim leading/trailing blank lines to check whether any user config remains
    if [ -z "$(tr -d '[:space:]' < "$tmp_file")" ]; then
      rm -f "$CONFIG_FILE" "$tmp_file" "${tmp_file}.top" "${tmp_file}.sections"
      ok "已移除 APICloud 配置，恢复 Codex 默认设置（备份保留于 ${LAST_TS_BACKUP}）。"
      return 0
    fi

    if ! validate_toml_syntax "$tmp_file"; then
      err "移除 APICloud 配置后 TOML 校验未通过，未修改原文件（备份位于 ${LAST_TS_BACKUP}）。"
      rm -f "$tmp_file" "${tmp_file}.top" "${tmp_file}.sections"
      return 1
    fi

    mv "$tmp_file" "$target_file"
    rm -f "${tmp_file}.top" "${tmp_file}.sections"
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
  print_menu

  CHOICE=""
  read_tty "请选择菜单项 [1-8, 默认 1]: " CHOICE || exit 1
  CHOICE="${CHOICE:-1}"

  SELECTED_MODEL=""
  case "$CHOICE" in
    1) SELECTED_MODEL="gpt-6.3-astra" ;;
    2) SELECTED_MODEL="gpt-6.2-astra" ;;
    3) SELECTED_MODEL="gpt-6.2-sol" ;;
    4) SELECTED_MODEL="gpt-6.1-sol" ;;
    5) SELECTED_MODEL="gpt-6-luna" ;;
    6) SELECTED_MODEL="gpt-5.4" ;;
    7) SELECTED_MODEL="gpt-5.3-codex-spark" ;;
    8)
      restore_default_config
      exit $?
      ;;
    q|Q|0)
      info "已取消。"
      exit 0
      ;;
    *)
      err "无效选项: ${CHOICE}（请输入 1-8 或 q）。"
      exit 1
      ;;
  esac

  if ! prompt_api_key; then
    exit 1
  fi

  if ! write_apicloud_config "$SELECTED_MODEL" "$SELECTED_KEY"; then
    exit 1
  fi
  validate_connection "$SELECTED_KEY"
  exit 0
}
