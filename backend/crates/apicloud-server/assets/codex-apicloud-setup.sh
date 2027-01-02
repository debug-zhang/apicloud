#!/usr/bin/env bash
# Codex APICloud Setup — non-destructive configuration manager (macOS / Linux)
#
# Run:  bash <(curl -fsSL '__APICLOUD_ORIGIN__/codex-apicloud-setup.sh')
#
# After launch, pick a menu item:
#   1..5 = switch to an APICloud model   6 = remove APICloud config (preserves all other sections)
#   7    = read-only network latency & config diagnostics
#   a    = local macOS Apple Silicon network accelerator (apicloud-edge)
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

  trim_trailing_slashes() {
    local val="$1"
    while [ "$val" != "/" ] && [ "${val%/}" != "$val" ]; do
      val="${val%/}"
    done
    printf '%s' "$val"
  }

  # Resolve CODEX_HOME or validate HOME cleanly (R2-116, R2-154)
  if [ -n "${CODEX_HOME:-}" ]; then
    if [ -z "$(printf '%s' "$CODEX_HOME" | tr -d '[:space:]')" ]; then
      err "环境变量 CODEX_HOME 不能仅包含空白字符，请指定有效路径。"
      exit 1
    fi
    case "$CODEX_HOME" in
      [[:space:]]*|*[[:space:]])
        err "环境变量 CODEX_HOME 包含前导或尾随空白字符，请去除多余空格或换行后重试。"
        exit 1
        ;;
    esac
    CODEX_DIR="$CODEX_HOME"
    case "$CODEX_DIR" in
      "~")
        if [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
          CODEX_DIR="$(trim_trailing_slashes "$HOME")"
        else
          err "环境变量 CODEX_HOME 使用了 ~ 但 HOME 无效或未设置。"
          exit 1
        fi
        ;;
      [~]/*)
        if [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
          NORM_HOME="$(trim_trailing_slashes "$HOME")"
          if [ "$NORM_HOME" = "/" ]; then
            CODEX_DIR="/${CODEX_DIR#\~/}"
          else
            CODEX_DIR="${NORM_HOME}/${CODEX_DIR#\~/}"
          fi
        else
          err "环境变量 CODEX_HOME 使用了 ~/ 但 HOME 无效或未设置。"
          exit 1
        fi
        ;;
    esac
    CODEX_DIR="$(trim_trailing_slashes "$CODEX_DIR")"
  elif [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
    CODEX_DIR="$(trim_trailing_slashes "$HOME")"
    if [ "$CODEX_DIR" = "/" ]; then
      CODEX_DIR="/.codex"
    else
      CODEX_DIR="${CODEX_DIR}/.codex"
    fi
  else
    err "环境变量 HOME 无效或未设置，且未指定 CODEX_HOME，无法定位 Codex 配置目录。"
    exit 1
  fi
  if [ "$CODEX_DIR" = "/" ]; then
    CONFIG_FILE="/config.toml"
    BACKUP_FILE="/config.toml.apicloud.bak"
  else
    CONFIG_FILE="${CODEX_DIR}/config.toml"
    BACKUP_FILE="${CODEX_DIR}/config.toml.apicloud.bak"
  fi

  # Track temporary files, directories & TTY echo state for guaranteed cleanup on EXIT/HUP/INT/QUIT/TERM (R2-083, R2-087)
  CLEANUP_FILES=()
  CLEANUP_DIRS=()
  CLEANUP_RM_DIRS=()
  ACTIVE_BG_PID=""
  TTY_ECHO_MUTED=0

  register_temp_file() {
    CLEANUP_FILES+=("$1")
  }

  register_temp_dir() {
    CLEANUP_DIRS+=("$1")
  }

  register_temp_rm_dir() {
    CLEANUP_RM_DIRS+=("$1")
  }

  cleanup_on_exit() {
    if [ -n "${ACTIVE_BG_PID:-}" ]; then
      kill "$ACTIVE_BG_PID" 2>/dev/null || true
      ACTIVE_BG_PID=""
    fi
    if [ "${TTY_ECHO_MUTED:-0}" = "1" ]; then
      stty echo < /dev/tty 2>/dev/null || stty echo 2>/dev/null || true
      TTY_ECHO_MUTED=0
    fi
    local f
    if [ "${#CLEANUP_FILES[@]}" -gt 0 ]; then
      for f in "${CLEANUP_FILES[@]}"; do
        [ -n "$f" ] && rm -f -- "$f" 2>/dev/null || true
      done
    fi
    local d
    if [ "${#CLEANUP_DIRS[@]}" -gt 0 ]; then
      for d in "${CLEANUP_DIRS[@]}"; do
        [ -n "$d" ] && rmdir -- "$d" 2>/dev/null || true
      done
    fi
    local rd
    if [ "${#CLEANUP_RM_DIRS[@]}" -gt 0 ]; then
      for rd in "${CLEANUP_RM_DIRS[@]}"; do
        if [ -n "$rd" ] && [ "$rd" != "/" ] && [ -d "$rd" ]; then
          rm -rf -- "$rd" 2>/dev/null || true
        fi
      done
    fi
  }
  trap 'cleanup_on_exit' EXIT
  trap 'cleanup_on_exit; exit 129' HUP
  trap 'cleanup_on_exit; exit 130' INT
  trap 'cleanup_on_exit; exit 131' QUIT
  trap 'cleanup_on_exit; exit 143' TERM

  # Shared BSD-awk / GNU-awk TOML 1.0 lexer & parser library (LC_ALL=C, decimal math only).
  # Uses sprintf("%c", 39) for single quote to avoid nested shell escaping issues.
  TOML_AWK_LIB='
    function init_toml(    i) {
      for (i = 1; i < 256; i++) TOML_ORD[sprintf("%c", i)] = i
      SQ = sprintf("%c", 39)
      DQ = sprintf("%c", 34)
      BS = sprintf("%c", 92)
      CR = sprintf("%c", 13)
      TAB = sprintf("%c", 9)
      US = sprintf("%c", 31)
      TRI_DQ = DQ DQ DQ
      TRI_SQ = SQ SQ SQ
    }

    function byte_ord(ch) {
      return (ch in TOML_ORD) ? TOML_ORD[ch] : -1
    }

    function is_bare_key_char(ch) {
      return (ch ~ /^[A-Za-z0-9_-]$/)
    }

    function is_valid_str_ctrl(code, allow_tab) {
      if (code < 0 || code == 127) return 0
      if (code < 32 && !(allow_tab && code == 9)) return 0
      return 1
    }

    function hex_val(s, expected_len,    i, ch, d, val) {
      if (length(s) != expected_len) return -1
      val = 0
      for (i = 1; i <= expected_len; i++) {
        ch = substr(s, i, 1)
        if (ch >= "0" && ch <= "9") d = byte_ord(ch) - 48
        else if (ch >= "A" && ch <= "F") d = byte_ord(ch) - 55
        else if (ch >= "a" && ch <= "f") d = byte_ord(ch) - 87
        else return -1
        val = val * 16 + d
      }
      return val
    }

    function utf8_from_cp(cp) {
      # Reject NUL (cannot safely reside inside awk strings), surrogates (D800..DFFF), and > 10FFFF
      if (cp < 1 || (cp >= 55296 && cp <= 57343) || cp > 1114111) return ""
      if (cp <= 127) return sprintf("%c", cp)
      if (cp <= 2047) {
        return sprintf("%c%c", 192 + int(cp / 64), 128 + (cp % 64))
      }
      if (cp <= 65535) {
        return sprintf("%c%c%c", 224 + int(cp / 4096), 128 + (int(cp / 64) % 64), 128 + (cp % 64))
      }
      return sprintf("%c%c%c%c", 240 + int(cp / 262144), 128 + (int(cp / 4096) % 64), 128 + (int(cp / 64) % 64), 128 + (cp % 64))
    }

    function decode_basic_esc(str, pos, res, allow_nul,    n, nxt, hx, cp, u8) {
      n = length(str)
      if (pos + 1 > n) return 0
      nxt = substr(str, pos + 1, 1)
      res["is_nul"] = 0
      if (nxt == "b") { res["val"] = sprintf("%c", 8); res["len"] = 2; return 1 }
      if (nxt == "t") { res["val"] = TAB; res["len"] = 2; return 1 }
      if (nxt == "n") { res["val"] = sprintf("%c", 10); res["len"] = 2; return 1 }
      if (nxt == "f") { res["val"] = sprintf("%c", 12); res["len"] = 2; return 1 }
      if (nxt == "r") { res["val"] = CR; res["len"] = 2; return 1 }
      if (nxt == DQ)  { res["val"] = DQ; res["len"] = 2; return 1 }
      if (nxt == BS)  { res["val"] = BS; res["len"] = 2; return 1 }
      if (nxt == "u") {
        if (pos + 5 > n) return 0
        hx = substr(str, pos + 2, 4)
        cp = hex_val(hx, 4)
        if (cp == 0 && allow_nul) { res["val"] = ""; res["is_nul"] = 1; res["len"] = 6; return 1 }
        u8 = utf8_from_cp(cp)
        if (u8 == "") return 0
        res["val"] = u8; res["len"] = 6; return 1
      }
      if (nxt == "U") {
        if (pos + 9 > n) return 0
        hx = substr(str, pos + 2, 8)
        cp = hex_val(hx, 8)
        if (cp == 0 && allow_nul) { res["val"] = ""; res["is_nul"] = 1; res["len"] = 10; return 1 }
        u8 = utf8_from_cp(cp)
        if (u8 == "") return 0
        res["val"] = u8; res["len"] = 10; return 1
      }
      return 0
    }

    # Strict TOML 1.0 key-segment parser supporting bare, basic-quoted (decoded), and literal-quoted keys.
    # Rejects whitespace inside bare keys, empty dot segments, and trailing junk after closing quotes.
    function parse_toml_key_segments(line, start_pos, mode, out_parts,    n, i, is_arr, seg, seg_count, ch, closed, res, code, rest) {
      n = length(line)
      i = start_pos
      while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == TAB)) i++
      is_arr = 0
      if (mode == "header") {
        if (i > n || substr(line, i, 1) != "[") return 0
        if (i + 1 <= n && substr(line, i + 1, 1) == "[") {
          is_arr = 1
          i += 2
        } else {
          i += 1
        }
      }
      seg_count = 0
      while (1) {
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == TAB)) i++
        if (i > n) return 0
        ch = substr(line, i, 1)
        seg = ""
        if (ch == DQ) {
          i++
          closed = 0
          while (i <= n) {
            ch = substr(line, i, 1)
            if (ch == BS) {
              delete res
              if (!decode_basic_esc(line, i, res)) return 0
              seg = seg res["val"]
              i += res["len"]
              continue
            }
            if (ch == DQ) { closed = 1; i++; break }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) return 0
            seg = seg ch
            i++
          }
          if (!closed) return 0
        } else if (ch == SQ) {
          i++
          closed = 0
          while (i <= n) {
            ch = substr(line, i, 1)
            if (ch == SQ) { closed = 1; i++; break }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) return 0
            seg = seg ch
            i++
          }
          if (!closed) return 0
        } else if (is_bare_key_char(ch)) {
          while (i <= n && is_bare_key_char(substr(line, i, 1))) {
            seg = seg substr(line, i, 1)
            i++
          }
        } else {
          return 0
        }
        seg_count++
        out_parts[seg_count] = seg
        while (i <= n && (substr(line, i, 1) == " " || substr(line, i, 1) == TAB)) i++
        if (i > n) return 0
        ch = substr(line, i, 1)
        if (ch == ".") {
          i++
          continue
        }
        if (mode == "header") {
          if (ch != "]") return 0
          if (is_arr) {
            if (i + 1 > n || substr(line, i + 1, 1) != "]") return 0
            rest = substr(line, i + 2)
          } else {
            rest = substr(line, i + 1)
          }
          if (!(rest ~ /^[ \t]*(#.*)?$/)) return 0
          out_parts["is_arr"] = is_arr
          return seg_count
        }
        if (ch == "=") {
          out_parts["eq_pos"] = i + 1
          return seg_count
        }
        return 0
      }
    }

    function parse_table_header(line, out_parts) {
      return parse_toml_key_segments(line, 1, "header", out_parts)
    }

    function parse_key_path(line, out_parts) {
      return parse_toml_key_segments(line, 1, "key", out_parts)
    }

    # Parse a single-line TOML basic or literal string value starting at start_pos (after `=`).
    # Decodes basic-string escapes; rejects unclosed quotes, invalid escapes, control bytes, and trailing junk.
    function parse_toml_string_value(line, start_pos, res,    n, p, ch, out, closed, esc_res, code, rest) {
      n = length(line)
      p = start_pos
      while (p <= n && (substr(line, p, 1) == " " || substr(line, p, 1) == TAB)) p++
      if (p > n) return 0
      ch = substr(line, p, 1)
      if (ch == DQ && substr(line, p, 3) != TRI_DQ) {
        p++; out = ""; closed = 0
        while (p <= n) {
          ch = substr(line, p, 1)
          if (ch == BS) {
            delete esc_res
            if (!decode_basic_esc(line, p, esc_res)) return 0
            out = out esc_res["val"]
            p += esc_res["len"]
            continue
          }
          if (ch == DQ) { closed = 1; p++; break }
          code = byte_ord(ch)
          if (!is_valid_str_ctrl(code, 1)) return 0
          out = out ch
          p++
        }
        if (!closed) return 0
        rest = substr(line, p)
        if (!(rest ~ /^[ \t]*(#.*)?$/)) return 0
        res["val"] = out
        return 1
      }
      if (ch == SQ && substr(line, p, 3) != TRI_SQ) {
        p++; out = ""; closed = 0
        while (p <= n) {
          ch = substr(line, p, 1)
          if (ch == SQ) { closed = 1; p++; break }
          code = byte_ord(ch)
          if (!is_valid_str_ctrl(code, 1)) return 0
          out = out ch
          p++
        }
        if (!closed) return 0
        rest = substr(line, p)
        if (!(rest ~ /^[ \t]*(#.*)?$/)) return 0
        res["val"] = out
        return 1
      }
      return 0
    }

    function canonical_path(parts, count,    i, out) {
      out = ""
      for (i = 1; i <= count; i++) {
        out = (i == 1) ? parts[i] : (out US parts[i])
      }
      return out
    }

    function is_managed_comment(line) {
      return (line ~ /^# Managed by APICloud \(https?:\/\/.+\)[ \t]*$/)
    }

    function is_reserved_openai_comment(line) {
      return (line ~ /^# \[APICloud disabled reserved openai\]/)
    }

    # Scan TOML multiline string and bracket/brace depth (does NOT carry backslash across EOL in """...""").
    function scan_toml_state(line, st,    i, n, ch, tri, in_dq1, in_sq1, esc, qrun, close_cnt) {
      n = length(line)
      i = 1
      in_dq1 = 0
      in_sq1 = 0
      esc = 0
      while (i <= n) {
        ch = substr(line, i, 1)
        tri = (i + 2 <= n) ? substr(line, i, 3) : ""
        if (st["in_dq"]) {
          if (esc) { esc = 0; i++; continue }
          if (ch == BS) {
            if (i == n) break
            esc = 1; i++; continue
          }
          if (tri == TRI_DQ) {
            qrun = 0
            while (i + qrun <= n && substr(line, i + qrun, 1) == DQ) qrun++
            close_cnt = (qrun > 5) ? 5 : qrun
            st["in_dq"] = 0
            i += close_cnt
            continue
          }
          i++; continue
        }
        if (st["in_sq"]) {
          if (tri == TRI_SQ) {
            qrun = 0
            while (i + qrun <= n && substr(line, i + qrun, 1) == SQ) qrun++
            close_cnt = (qrun > 5) ? 5 : qrun
            st["in_sq"] = 0
            i += close_cnt
            continue
          }
          i++; continue
        }
        if (in_dq1) {
          if (esc) { esc = 0; i++; continue }
          if (ch == BS) { esc = 1; i++; continue }
          if (ch == DQ) in_dq1 = 0
          i++; continue
        }
        if (in_sq1) {
          if (ch == SQ) in_sq1 = 0
          i++; continue
        }
        if (ch == "#") break
        if (tri == TRI_DQ) { st["in_dq"] = 1; i += 3; continue }
        if (tri == TRI_SQ) { st["in_sq"] = 1; i += 3; continue }
        if (ch == DQ) { in_dq1 = 1; i++; continue }
        if (ch == SQ) { in_sq1 = 1; i++; continue }
        if (ch == "[") st["bracket"]++
        else if (ch == "]" && st["bracket"] > 0) st["bracket"]--
        else if (ch == "{") st["brace"]++
        else if (ch == "}" && st["brace"] > 0) st["brace"]--
        i++
      }
    }

    function is_openai_provider_parts(parts, count) {
      return (count >= 2 && parts[1] == "model_providers" && parts[2] == "OpenAI")
    }

    function is_reserved_openai_lower_parts(parts, count) {
      return (count >= 2 && parts[1] == "model_providers" && parts[2] == "openai")
    }
  '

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
  # Guaranteed TTY echo restoration on Ctrl+C / SIGTERM / SIGHUP / SIGQUIT / EXIT via global trap state (R2-087).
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

  # Trim leading/trailing ASCII whitespace and trailing CR without stripping embedded CR (R2-116)
  trim_input() {
    printf '%s' "$1" | LC_ALL=C awk '
      {
        if (NR > 1) exit 2
        line = $0
        while (sub(/^([ \t]|\302\240|\343\200\200)+/, "", line) > 0) {}
        while (sub(/([ \t\r]|\302\240|\343\200\200)+$/, "", line) > 0) {}
        printf "%s", line
      }
    '
  }

  # Check if a regular file contains any NUL byte (fail closed on binary input)
  has_nul_bytes() {
    local path="$1"
    [ -f "$path" ] || return 1
    if command -v python3 >/dev/null 2>&1; then
      python3 - "$path" <<'PY' 2>/dev/null
import sys
with open(sys.argv[1], "rb") as f:
    for chunk in iter(lambda: f.read(65536), b""):
        if b"\x00" in chunk:
            sys.exit(0)
sys.exit(1)
PY
      return $?
    fi
    local orig_sz stripped_sz
    orig_sz="$(LC_ALL=C wc -c < "$path" | tr -d '[:space:]')"
    stripped_sz="$(LC_ALL=C tr -d '\000' < "$path" | LC_ALL=C wc -c | tr -d '[:space:]')"
    [ "$orig_sz" != "$stripped_sz" ]
  }

  # Create a directory only if absent so existing read-only dirs or symlink parents keep their mode
  ensure_dir_secure() {
    local dir="$1"
    if [ -d "$dir" ]; then
      return 0
    fi
    if [ -e "$dir" ]; then
      err "目标路径已存在但不是目录: ${dir}"
      return 1
    fi
    if ! mkdir -p -- "$dir"; then
      err "无法创建目录: ${dir}"
      return 1
    fi
    chmod -- 700 "$dir" 2>/dev/null || true
    return 0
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
    local target=""
    local parent=""
    while [ -L "$cur" ]; do
      if [ "$depth" -ge 16 ]; then
        err "检测到超过 16 层的符号链接循环，已拒绝写入: ${path}"
        return 1
      fi
      target="$(readlink -- "$cur" 2>/dev/null || true)"
      if [ -z "$target" ]; then
        err "无法解析符号链接目标: ${cur}"
        return 1
      fi
      case "$target" in
        /*) cur="$target" ;;
        *)
          parent="$(dirname -- "$cur")"
          cur="${parent}/${target}"
          ;;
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

  # Sanitize API key: fail closed on multi-line input, embedded CR, non-ASCII, or control chars;
  # strip leading/trailing ASCII spaces, trailing CR, UTF-8 NBSP (U+00A0), and full-width space (U+3000) (R2-155, R2-249).
  sanitize_api_key() {
    LC_ALL=C awk '
      BEGIN {
        for (i = 1; i < 256; i++) ord[sprintf("%c", i)] = i
        val = ""
      }
      NR > 1 { exit 2 }
      {
        line = $0
        while (sub(/^([ \t]|\302\240|\343\200\200)+/, "", line) > 0) {}
        while (sub(/([ \t\r]|\302\240|\343\200\200)+$/, "", line) > 0) {}
        n = length(line)
        for (i = 1; i <= n; i++) {
          ch = substr(line, i, 1)
          code = (ch in ord) ? ord[ch] : -1
          # Only allow visible ASCII 0x21 (!)..0x7E (~) inside API key
          if (code < 33 || code > 126) exit 2
        }
        val = line
      }
      END {
        if (val != "") printf "%s", val
      }
    '
  }

  # Extract existing bearer token STRICTLY inside `[model_providers.OpenAI]` across all 5 TOML 1.0
  # provider styles (standard table, dotted key, `[model_providers]` sub-key, inline `OpenAI = {...}`,
  # top-level `model_providers = {...}`). Rejects unclosed quotes/invalid escapes/control bytes (R2-081, R2-085).
  detect_existing_key() {
    if [ ! -f "$CONFIG_FILE" ] || [ -d "$CONFIG_FILE" ]; then
      return 0
    fi
    if has_nul_bytes "$CONFIG_FILE"; then
      return 0
    fi
    LC_ALL=C awk "${TOML_AWK_LIB}"'
      function scan_inline_oai_tok(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl, tres) {
        sub(/^[ \t]+/, "", raw_tbl)
        if (substr(raw_tbl, 1, 1) != "{") return
        n = length(raw_tbl)
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
        cur_seg = ""; done_tbl = 0
        for (i = 2; i <= n; i++) {
          ch = substr(raw_tbl, i, 1)
          if (idq) {
            if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
            if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
            if (substr(raw_tbl, i, 3) == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (isq) {
            if (substr(raw_tbl, i, 3) == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (idq1) {
            if (esc) { esc = 0 } else if (ch == BS) { esc = 1 } else if (ch == DQ) { idq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (isq1) {
            if (ch == SQ) { isq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (ch == "#") {
            while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
            cur_seg = cur_seg " "; continue
          }
          tri = substr(raw_tbl, i, 3)
          if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
          if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
          if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
          if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
          if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
          if (ch == "}") {
            if (cd == 0) { done_tbl = 1 } else { cd--; cur_seg = cur_seg ch; continue }
          }
          if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
            gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
            if (cur_seg != "") {
              delete ep
              ecnt = parse_key_path(cur_seg, ep)
              if (ecnt == 1 && ep[1] == "experimental_bearer_token") {
                vraw = substr(cur_seg, ep["eq_pos"])
                delete tres
                if (parse_toml_string_value(vraw, 1, tres)) { print tres["val"] }
                exit 0
              }
            }
            cur_seg = ""
            if (done_tbl) break
            continue
          }
          if (ch == "\n" || ch == "\r") { cur_seg = cur_seg " " } else { cur_seg = cur_seg ch }
        }
      }
      function scan_inline_mp_tok(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl, tres) {
        sub(/^[ \t]+/, "", raw_tbl)
        if (substr(raw_tbl, 1, 1) != "{") return
        n = length(raw_tbl)
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
        cur_seg = ""; done_tbl = 0
        for (i = 2; i <= n; i++) {
          ch = substr(raw_tbl, i, 1)
          if (idq) {
            if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
            if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
            if (substr(raw_tbl, i, 3) == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (isq) {
            if (substr(raw_tbl, i, 3) == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (idq1) {
            if (esc) { esc = 0 } else if (ch == BS) { esc = 1 } else if (ch == DQ) { idq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (isq1) {
            if (ch == SQ) { isq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (ch == "#") {
            while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
            cur_seg = cur_seg " "; continue
          }
          tri = substr(raw_tbl, i, 3)
          if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
          if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
          if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
          if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
          if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
          if (ch == "}") {
            if (cd == 0) { done_tbl = 1 } else { cd--; cur_seg = cur_seg ch; continue }
          }
          if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
            gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
            if (cur_seg != "") {
              delete ep
              ecnt = parse_key_path(cur_seg, ep)
              if (ecnt == 1 && ep[1] == "OpenAI") {
                vraw = substr(cur_seg, ep["eq_pos"])
                scan_inline_oai_tok(vraw)
              } else if (ecnt == 2 && ep[1] == "OpenAI" && ep[2] == "experimental_bearer_token") {
                vraw = substr(cur_seg, ep["eq_pos"])
                delete tres
                if (parse_toml_string_value(vraw, 1, tres)) { print tres["val"] }
                exit 0
              }
            }
            cur_seg = ""
            if (done_tbl) break
            continue
          }
          if (ch == "\n" || ch == "\r") { cur_seg = cur_seg " " } else { cur_seg = cur_seg ch }
        }
      }
      BEGIN {
        init_toml()
        in_sec = 0; in_mp = 0; in_openai = 0
        in_inline_kind = ""; inline_buf = ""
        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        if (in_inline_kind != "") {
          inline_buf = inline_buf "\n" line
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            if (in_inline_kind == "mp") scan_inline_mp_tok(inline_buf)
            else scan_inline_oai_tok(inline_buf)
            in_inline_kind = ""; inline_buf = ""
          }
          next
        }
        in_ml = (st["in_dq"] || st["in_sq"])

        if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
          delete hparts
          hcnt = parse_table_header(line, hparts)
          if (hcnt > 0) {
            in_sec = 1
            in_mp = (!hparts["is_arr"] && hcnt == 1 && hparts[1] == "model_providers") ? 1 : 0
            in_openai = (!hparts["is_arr"] && hcnt == 2 && hparts[1] == "model_providers" && hparts[2] == "OpenAI") ? 1 : 0
            next
          }

          delete kparts
          kcnt = parse_key_path(line, kparts)
          if (kcnt > 0) {
            raw_v = substr(line, kparts["eq_pos"])
            if ((in_openai && kcnt == 1 && kparts[1] == "experimental_bearer_token") || (in_mp && kcnt == 2 && kparts[1] == "OpenAI" && kparts[2] == "experimental_bearer_token") || (!in_sec && kcnt == 3 && kparts[1] == "model_providers" && kparts[2] == "OpenAI" && kparts[3] == "experimental_bearer_token")) {
              delete tres
              if (parse_toml_string_value(line, kparts["eq_pos"], tres)) { print tres["val"] }
              exit 0
            } else if (!in_sec && kcnt == 1 && kparts[1] == "model_providers") {
              trim_v = raw_v
              sub(/^[ \t]+/, "", trim_v)
              if (substr(trim_v, 1, 1) == "{") {
                scan_toml_state(line, st)
                if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                  in_inline_kind = "mp"; inline_buf = trim_v
                } else {
                  scan_inline_mp_tok(trim_v)
                }
                next
              }
            } else if ((in_mp && kcnt == 1 && kparts[1] == "OpenAI") || (!in_sec && kcnt == 2 && kparts[1] == "model_providers" && kparts[2] == "OpenAI")) {
              trim_v = raw_v
              sub(/^[ \t]+/, "", trim_v)
              if (substr(trim_v, 1, 1) == "{") {
                scan_toml_state(line, st)
                if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                  in_inline_kind = "oai"; inline_buf = trim_v
                } else {
                  scan_inline_oai_tok(trim_v)
                }
                next
              }
            }
          }
        }
        scan_toml_state(line, st)
      }
    ' "$CONFIG_FILE"
  }

  # Escape a string for safe inclusion inside TOML double quotes & curl --config double quotes.
  # Rejects/escapes all ASCII control bytes 0x00..0x1F and 0x7F (R2-249).
  toml_escape() {
    LC_ALL=C awk '
      BEGIN {
        for (i = 1; i < 256; i++) ord[sprintf("%c", i)] = i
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

  # Verify a URL is HTTPS or strictly loopback HTTP (case-insensitive scheme/host; blocks userinfo '@' bypass).
  is_safe_transport_url() {
    local raw="$1"
    local lc=""
    lc="$(printf '%s' "$raw" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
    case "$lc" in
      https://*) return 0 ;;
      http://*)
        local rest="${lc#http://}"
        local authority="${rest%%/*}"
        authority="${authority%%\?*}"
        authority="${authority%%#*}"
        # Any userinfo '@' (e.g. http://localhost:8080@evil.example/v1) MUST NOT bypass warning
        case "$authority" in
          *@*) return 1 ;;
        esac
        case "$authority" in
          localhost|localhost:*|127.0.0.1|127.0.0.1:*|\[::1\]|\[::1\]:*) return 0 ;;
        esac
        return 1
        ;;
      *) return 1 ;;
    esac
  }

  # Warn & require confirmation before transmitting/storing bearer token over non-loopback plain HTTP (R2-249)
  confirm_transport_security() {
    local clean_base clean_orig
    clean_base="$(trim_trailing_slashes "$APICLOUD_BASE_URL")"
    clean_orig="$(trim_trailing_slashes "$APICLOUD_ORIGIN")"
    if is_safe_transport_url "$clean_base" && is_safe_transport_url "$clean_orig"; then
      return 0
    fi
    if [ "${APICLOUD_ALLOW_INSECURE_HTTP:-0}" = "1" ]; then
      warn "当前网关地址使用明文 HTTP (${clean_base})，已通过 APICLOUD_ALLOW_INSECURE_HTTP=1 显式放行。"
      return 0
    fi
    warn "安全警告：当前网关地址使用明文 HTTP (${clean_base})，API Key 将在网络上以明文传输！"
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

  mask_key_preview() {
    local k="$1"
    local klen="${#k}"
    if [ "$klen" -le 8 ]; then
      printf '***'
    elif [ "$klen" -le 14 ]; then
      printf '%s...' "${k:0:4}"
    else
      printf '%s...' "${k:0:8}"
    fi
  }

  is_placeholder_key() {
    [ "$1" = "sk-your-apicloud-key" ]
  }

  explain_invalid_key() {
    local raw="$1"
    local trimmed=""
    trimmed="$(printf '%s' "$raw" | LC_ALL=C awk '
      /^[ \t\r]*$/ { next }
      { sub(/^[ \t]+/, ""); sub(/[ \t\r]+$/, ""); printf "%s", $0; exit }
    ')"
    if [ -n "$trimmed" ]; then
      case "$trimmed" in
        [Bb][Ee][Aa][Rr][Ee][Rr][[:space:]]*|*" "*|*"	"*)
          err "检测到前缀 \"Bearer \" 或空格，请仅粘贴纯 API Key（如 sk-...）。"
          return 0
          ;;
      esac
    fi
    return 1
  }

  prompt_api_key() {
    local skip_existing="${1:-0}"
    local existing_key=""
    local masked=""
    local input_key=""
    local attempt=1
    local max_attempts=1

    if [ -n "${APICLOUD_API_KEY:-}" ]; then
      if ! SELECTED_KEY="$(printf '%s\n' "$APICLOUD_API_KEY" | sanitize_api_key)"; then
        if ! explain_invalid_key "$APICLOUD_API_KEY"; then
          err "环境变量 APICLOUD_API_KEY 包含非法字符（仅允许单行可见 ASCII 字符）。"
        fi
        return 1
      fi
      if [ -z "$SELECTED_KEY" ]; then
        err "环境变量 APICLOUD_API_KEY 内容无效或为空。"
        return 1
      fi
      if is_placeholder_key "$SELECTED_KEY"; then
        err "环境变量 APICLOUD_API_KEY 为示例占位符 sk-your-apicloud-key，请替换为真实 API Key。"
        return 1
      fi
      ok "已从环境变量 APICLOUD_API_KEY 读取密钥 ($(mask_key_preview "$SELECTED_KEY"))"
      return 0
    fi

    if [ "$skip_existing" != "1" ]; then
      existing_key="$(detect_existing_key || true)"
      if [ -n "$existing_key" ]; then
        # Sanitize existing key BEFORE rendering masked prefix to prevent terminal escape injection (R2-249)
        if ! existing_key="$(printf '%s\n' "$existing_key" | sanitize_api_key)"; then
          existing_key=""
        fi
      fi
      if is_placeholder_key "$existing_key"; then
        existing_key=""
      fi
    fi

    if has_usable_tty; then
      max_attempts=3
    fi

    while [ "$attempt" -le "$max_attempts" ]; do
      input_key=""
      if [ "$attempt" -eq 1 ] && [ -n "$existing_key" ]; then
        masked="$(mask_key_preview "$existing_key")"
        read_tty_secret "请输入 APICloud API Key (直接回车沿用当前 ${masked}，输入不可见): " input_key || return 1
        if [ -z "$input_key" ]; then
          SELECTED_KEY="$existing_key"
          return 0
        fi
      else
        read_tty_secret "请输入 APICloud API Key (sk-...，输入不可见): " input_key || return 1
      fi

      if ! SELECTED_KEY="$(printf '%s\n' "$input_key" | sanitize_api_key)"; then
        if ! explain_invalid_key "$input_key"; then
          err "API Key 包含非法字符（仅允许单行可见 ASCII 字符，请检查是否误复制了不可见字符、换行或中文）。"
        fi
      elif [ -z "$SELECTED_KEY" ]; then
        err "API Key 不能为空。"
      elif is_placeholder_key "$SELECTED_KEY"; then
        err "检测到示例占位符 sk-your-apicloud-key，请输入在 APICloud 控制台创建的真实 API Key。"
      else
        return 0
      fi

      if [ "$attempt" -lt "$max_attempts" ]; then
        warn "请重新输入 API Key（第 $((attempt + 1))/${max_attempts} 次尝试）。"
      fi
      attempt=$((attempt + 1))
    done
    return 1
  }

  LAST_TS_BACKUP=""
  backup_existing_config() {
    ensure_dir_secure "$CODEX_DIR" || return 1
    LAST_TS_BACKUP=""
    if [ -f "$CONFIG_FILE" ] && [ ! -d "$CONFIG_FILE" ]; then
      if [ ! -e "$BACKUP_FILE" ] && [ ! -L "$BACKUP_FILE" ]; then
        if ! cp -- "$CONFIG_FILE" "$BACKUP_FILE"; then
          err "创建首次配置备份失败: ${BACKUP_FILE}"
          return 1
        fi
        chmod -- 600 "$BACKUP_FILE" 2>/dev/null || true
        info "已保存首次配置备份至 ${BACKUP_FILE}"
      elif [ -L "$BACKUP_FILE" ] || [ -d "$BACKUP_FILE" ]; then
        warn "跳过异常首次备份路径（非普通文件）: ${BACKUP_FILE}"
      fi

      local ts_now=""
      local pid_padded=""
      ts_now="$(date +%Y%m%d-%H%M%S)"
      printf -v pid_padded '%010d' "$$"
      local ts_prefix="${CODEX_DIR}/config.toml.apicloud.${ts_now}-${pid_padded}"
      if ! LAST_TS_BACKUP="$(mktemp -- "${ts_prefix}.XXXXXX")"; then
        err "无法创建安全时间戳备份文件。"
        return 1
      fi
      if ! cp -- "$CONFIG_FILE" "$LAST_TS_BACKUP"; then
        rm -f -- "$LAST_TS_BACKUP" 2>/dev/null || true
        err "备份当前配置失败: ${LAST_TS_BACKUP}"
        return 1
      fi
      chmod -- 600 "$LAST_TS_BACKUP" 2>/dev/null || true
      info "已备份当前配置至 ${LAST_TS_BACKUP}"

      # Safe whitespace-proof backup rotation (keep 5 newest timestamped backups, R2-086)
      local backups=()
      local bfile=""
      for bfile in "${CODEX_DIR}"/config.toml.apicloud.[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]-[0-9][0-9][0-9][0-9][0-9][0-9]-*; do
        [ -f "$bfile" ] && [ ! -L "$bfile" ] && backups+=("$bfile")
      done
      local total="${#backups[@]}"
      if [ "$total" -gt 5 ]; then
        local remove_count
        remove_count=$((total - 5))
        local i=0
        while [ "$i" -lt "$remove_count" ]; do
          rm -f -- "${backups[$i]}" 2>/dev/null || true
          i=$((i + 1))
        done
      fi
    fi
    return 0
  }

  # Hardened TOML 1.0 validator:
  # - Built-in BSD-awk structural + semantic check (works on stock macOS Python 3.9 without tomllib)
  # - Plus authoritative python3 tomllib check when Python 3.11+ is installed (R2-080)
  validate_toml_syntax() {
    local target="$1"
    if has_nul_bytes "$target"; then
      return 1
    fi
    if ! LC_ALL=C awk "${TOML_AWK_LIB}"'
      function pop_stack(expected,    slen) {
        slen = length(stack)
        if (slen == 0 || substr(stack, slen, 1) != expected) { bad = 1; return 0 }
        stack = substr(stack, 1, slen - 1)
        if (expected == "{") {
          inline_depth--
          if (inline_depth < 0) bad = 1
        }
        return 1
      }

      function top_stack() {
        return (length(stack) > 0) ? substr(stack, length(stack), 1) : ""
      }

      function clear_descendants(arr, prefix,    k, plen) {
        plen = length(prefix)
        for (k in arr) {
          if (k == prefix || substr(k, 1, plen + 1) == (prefix US)) {
            delete arr[k]
          }
        }
      }

      function is_valid_toml_bare_scalar(tok) {
        if (tok == "") return 0
        if (tok == "true" || tok == "false") return 1
        if (tok ~ /^[+-]?(inf|nan)$/) return 1
        if (tok ~ /^0x[0-9A-Fa-f](_?[0-9A-Fa-f])*$/) return 1
        if (tok ~ /^0o[0-7](_?[0-7])*$/) return 1
        if (tok ~ /^0b[01](_?[01])*$/) return 1
        if (tok ~ /^[+-]?(0|[1-9](_?[0-9])*)$/) return 1
        if (tok ~ /^[+-]?(0|[1-9](_?[0-9])*)(\.[0-9](_?[0-9])*)([eE][+-]?[0-9](_?[0-9])*)?$/) return 1
        if (tok ~ /^[+-]?(0|[1-9](_?[0-9])*)[eE][+-]?[0-9](_?[0-9])*$/) return 1
        if (tok ~ /^[0-9][0-9]:[0-9][0-9]:[0-9][0-9](\.[0-9]+)?$/) return 1
        if (tok ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/) return 1
        if (tok ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9][Tt ][0-9][0-9]:[0-9][0-9]:[0-9][0-9](\.[0-9]+)?([Zz]|[+-][0-9][0-9]:[0-9][0-9])?$/) return 1
        return 0
      }

      function check_and_record_key(tbl, parts, cnt, val_kind,    p, full, parent) {
        # val_kind: "scalar", "inline", "array"
        parent = tbl
        for (p = 1; p < cnt; p++) {
          full = (parent == "") ? parts[p] : (parent US parts[p])
          if (full in table_explicit || full in table_array) { bad = 1; return 0 }
          if (full in key_kind) {
            if (key_kind[full] != "dotted") { bad = 1; return 0 }
          } else {
            key_kind[full] = "dotted"
          }
          parent = full
        }
        full = (parent == "") ? parts[cnt] : (parent US parts[cnt])
        if (full in key_kind) { bad = 1; return 0 }
        if (full in table_explicit || full in table_array) { bad = 1; return 0 }
        key_kind[full] = val_kind
        return 1
      }

      function check_comment_ctrl(s, start_i,    ci, sn) {
        sn = length(s)
        for (ci = start_i; ci <= sn; ci++) {
          if (!is_valid_str_ctrl(byte_ord(substr(s, ci, 1)), 1)) { bad = 1; return 0 }
        }
        return 1
      }

      function check_rest_eol_or_comment(s, pos,    rp, sn) {
        sn = length(s)
        rp = pos
        while (rp <= sn && (substr(s, rp, 1) == " " || substr(s, rp, 1) == TAB)) rp++
        if (rp > sn) return 1
        if (substr(s, rp, 1) == "#") return check_comment_ctrl(s, rp + 1)
        bad = 1
        return 0
      }

      function check_and_record_inline_key(fid, parts, cnt, val_kind,    p, full, parent) {
        parent = ""
        for (p = 1; p < cnt; p++) {
          full = (parent == "") ? parts[p] : (parent US parts[p])
          if ((fid US full) in inline_keys) {
            if (inline_keys[fid US full] != "dotted") { bad = 1; return 0 }
          } else {
            inline_keys[fid US full] = "dotted"
          }
          parent = full
        }
        full = (parent == "") ? parts[cnt] : (parent US parts[cnt])
        if ((fid US full) in inline_keys) { bad = 1; return 0 }
        inline_keys[fid US full] = val_kind
        return 1
      }

      function mark_container_value_done() {
        if (top_stack() == "{") inline_after_val[inline_depth] = 1
        else if (top_stack() == "[") {
          arr_after_val[arr_depth] = 1
          arr_expect_val[arr_depth] = 0
        }
      }

      function mark_container_value_started() {
        if (top_stack() == "{") inline_saw_comma[inline_depth] = 0
        else if (top_stack() == "[") {
          if (arr_after_val[arr_depth] == 1) { bad = 1; return 0 }
          arr_expect_val[arr_depth] = 0
        }
        return 1
      }

      function scan_value_chars(line, start_pos,    n, i, ch, tri, qrun, close_cnt, res, code, rest_after_ml, ikparts, ikcnt, nxtp, ik_ch, ikind, sc_end, sc_tok) {
        n = length(line)
        i = start_pos
        while (i <= n) {
          ch = substr(line, i, 1)
          tri = (i + 2 <= n) ? substr(line, i, 3) : ""
          if (in_dq) {
            if (ch == BS) {
              if (i == n) break
              if (substr(line, i + 1) ~ /^[ \t]+$/) break
              delete res
              if (!decode_basic_esc(line, i, res, 1)) { bad = 1; return }
              i += res["len"]
              continue
            }
            if (tri == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_dq = 0
              i += close_cnt
              if (length(stack) == 0) {
                check_rest_eol_or_comment(line, i)
                return
              }
              mark_container_value_done()
              if (i <= n) {
                rest_after_ml = substr(line, i)
                if (substr(rest_after_ml, 1, 1) != " " && substr(rest_after_ml, 1, 1) != TAB && substr(rest_after_ml, 1, 1) != "," && substr(rest_after_ml, 1, 1) != "]" && substr(rest_after_ml, 1, 1) != "}" && substr(rest_after_ml, 1, 1) != "#") {
                  bad = 1; return
                }
              }
              continue
            }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) { bad = 1; return }
            i++; continue
          }
          if (in_sq) {
            if (tri == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(line, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              in_sq = 0
              i += close_cnt
              if (length(stack) == 0) {
                check_rest_eol_or_comment(line, i)
                return
              }
              mark_container_value_done()
              if (i <= n) {
                rest_after_ml = substr(line, i)
                if (substr(rest_after_ml, 1, 1) != " " && substr(rest_after_ml, 1, 1) != TAB && substr(rest_after_ml, 1, 1) != "," && substr(rest_after_ml, 1, 1) != "]" && substr(rest_after_ml, 1, 1) != "}" && substr(rest_after_ml, 1, 1) != "#") {
                  bad = 1; return
                }
              }
              continue
            }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) { bad = 1; return }
            i++; continue
          }
          if (in_dq1) {
            if (ch == BS) {
              delete res
              if (!decode_basic_esc(line, i, res, 1)) { bad = 1; return }
              i += res["len"]
              continue
            }
            if (ch == DQ) {
              in_dq1 = 0
              i++
              if (length(stack) == 0) {
                check_rest_eol_or_comment(line, i)
                return
              }
              mark_container_value_done()
              continue
            }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) { bad = 1; return }
            i++; continue
          }
          if (in_sq1) {
            if (ch == SQ) {
              in_sq1 = 0
              i++
              if (length(stack) == 0) {
                check_rest_eol_or_comment(line, i)
                return
              }
              mark_container_value_done()
              continue
            }
            code = byte_ord(ch)
            if (!is_valid_str_ctrl(code, 1)) { bad = 1; return }
            i++; continue
          }

          if (ch == "#") {
            if (index(stack, "{") > 0) { bad = 1; return }
            check_comment_ctrl(line, i + 1)
            return
          }
          if (ch == " " || ch == TAB) { i++; continue }
          code = byte_ord(ch)
          if (!is_valid_str_ctrl(code, 1)) { bad = 1; return }

          # After a completed value inside an inline table, only `,`, `}`, `#`, or whitespace are allowed
          if (top_stack() == "{" && inline_expect_key[inline_depth] == 0 && inline_after_val[inline_depth] == 1 && ch != "," && ch != "}") {
            bad = 1; return
          }
          # After a completed value inside an array, only `,`, `]`, `#`, or whitespace are allowed
          if (top_stack() == "[" && arr_after_val[arr_depth] == 1 && ch != "," && ch != "]") {
            bad = 1; return
          }

          # Inside an inline table expecting a key name: parse & check duplicate keys per frame
          if (top_stack() == "{" && inline_expect_key[inline_depth] == 1 && ch != "}") {
            delete ikparts
            ikcnt = parse_toml_key_segments(line, i, "key", ikparts)
            if (ikcnt == 0) { bad = 1; return }
            nxtp = ikparts["eq_pos"]
            while (nxtp <= n && (substr(line, nxtp, 1) == " " || substr(line, nxtp, 1) == TAB)) nxtp++
            if (nxtp > n) { bad = 1; return }
            ik_ch = substr(line, nxtp, 1)
            ikind = "scalar"
            if (ik_ch == "{") ikind = "inline"
            else if (ik_ch == "[") ikind = "array"
            if (!check_and_record_inline_key(frame_id[inline_depth], ikparts, ikcnt, ikind)) return
            inline_expect_key[inline_depth] = 0
            inline_after_val[inline_depth] = 0
            inline_saw_comma[inline_depth] = 0
            i = nxtp
            continue
          }

          if (tri == TRI_DQ) { if (!mark_container_value_started()) return; in_dq = 1; i += 3; continue }
          if (tri == TRI_SQ) { if (!mark_container_value_started()) return; in_sq = 1; i += 3; continue }
          if (ch == DQ) { if (!mark_container_value_started()) return; in_dq1 = 1; i++; continue }
          if (ch == SQ) { if (!mark_container_value_started()) return; in_sq1 = 1; i++; continue }

          if (ch == "[") {
            if (!mark_container_value_started()) return
            stack = stack "["
            arr_depth++
            arr_expect_val[arr_depth] = 1
            arr_after_val[arr_depth] = 0
            i++; continue
          }
          if (ch == "]") {
            if (!pop_stack("[")) return
            arr_depth--
            i++
            if (length(stack) == 0) {
              check_rest_eol_or_comment(line, i)
              return
            }
            mark_container_value_done()
            continue
          }
          if (ch == "{") {
            if (!mark_container_value_started()) return
            stack = stack "{"
            inline_depth++
            inline_frame_seq++
            frame_id[inline_depth] = inline_frame_seq
            inline_saw_comma[inline_depth] = 0
            inline_expect_key[inline_depth] = 1
            inline_after_val[inline_depth] = 0
            i++; continue
          }
          if (ch == "}") {
            if (top_stack() == "{" && inline_saw_comma[inline_depth] == 1) { bad = 1; return }
            if (!pop_stack("{")) return
            i++
            if (length(stack) == 0) {
              check_rest_eol_or_comment(line, i)
              return
            }
            mark_container_value_done()
            continue
          }
          if (ch == "," && top_stack() == "{") {
            if (inline_expect_key[inline_depth] == 1 || inline_saw_comma[inline_depth] == 1) { bad = 1; return }
            inline_saw_comma[inline_depth] = 1
            inline_expect_key[inline_depth] = 1
            inline_after_val[inline_depth] = 0
            i++; continue
          }
          if (ch == "," && top_stack() == "[") {
            if (arr_expect_val[arr_depth] == 1) { bad = 1; return }
            arr_expect_val[arr_depth] = 1
            arr_after_val[arr_depth] = 0
            i++; continue
          }
          if (top_stack() == "{") {
            if (ch == "=") { bad = 1; return }
            inline_saw_comma[inline_depth] = 0
            sc_end = i
            while (sc_end <= n && substr(line, sc_end, 1) != "," && substr(line, sc_end, 1) != "}" && substr(line, sc_end, 1) != "#") {
              if (!is_valid_str_ctrl(byte_ord(substr(line, sc_end, 1)), 1)) { bad = 1; return }
              sc_end++
            }
            sc_tok = substr(line, i, sc_end - i)
            sub(/[ \t]+$/, "", sc_tok)
            if (!is_valid_toml_bare_scalar(sc_tok)) { bad = 1; return }
            inline_after_val[inline_depth] = 1
            i = sc_end
            continue
          }
          if (top_stack() == "[") {
            if (arr_after_val[arr_depth] == 1) { bad = 1; return }
            sc_end = i
            while (sc_end <= n && substr(line, sc_end, 1) != "," && substr(line, sc_end, 1) != "]" && substr(line, sc_end, 1) != "#") {
              if (!is_valid_str_ctrl(byte_ord(substr(line, sc_end, 1)), 1)) { bad = 1; return }
              sc_end++
            }
            sc_tok = substr(line, i, sc_end - i)
            sub(/[ \t]+$/, "", sc_tok)
            if (!is_valid_toml_bare_scalar(sc_tok)) { bad = 1; return }
            arr_after_val[arr_depth] = 1
            arr_expect_val[arr_depth] = 0
            i = sc_end
            continue
          }
          # Top-level unquoted scalar (number/bool/date-time)
          if (length(stack) == 0) {
            sc_end = i
            while (sc_end <= n && substr(line, sc_end, 1) != "#") {
              if (!is_valid_str_ctrl(byte_ord(substr(line, sc_end, 1)), 1)) { bad = 1; return }
              sc_end++
            }
            sc_tok = substr(line, i, sc_end - i)
            sub(/[ \t]+$/, "", sc_tok)
            if (!is_valid_toml_bare_scalar(sc_tok)) { bad = 1; return }
            if (sc_end <= n && substr(line, sc_end, 1) == "#") {
              check_comment_ctrl(line, sc_end + 1)
            }
            return
          }
          i++
        }
        if (in_dq1 || in_sq1 || (!in_dq && !in_sq && index(stack, "{") > 0)) bad = 1
      }

      BEGIN {
        init_toml()
        in_dq = 0; in_sq = 0; in_dq1 = 0; in_sq1 = 0
        stack = ""; inline_depth = 0; inline_frame_seq = 0; arr_depth = 0; bad = 0
        cur_table = ""
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        # Reject any bare CR left inside the line
        if (index(line, CR) > 0) { bad = 1; exit 1 }

        in_ml = (in_dq || in_sq)
        if (in_ml || length(stack) > 0) {
          scan_value_chars(line, 1)
          if (bad) exit 1
          next
        }

        if (line ~ /^[ \t]*(#.*)?$/) {
          cpos = index(line, "#")
          if (cpos > 0 && !check_comment_ctrl(line, cpos + 1)) exit 1
          next
        }

        # Table header
        if (line ~ /^[ \t]*\[/) {
          delete hparts
          hcnt = parse_table_header(line, hparts)
          if (hcnt == 0) { bad = 1; exit 1 }
          cpos = 0
          {
            # Validate control bytes inside any trailing comment after header `]`
            hin_dq = 0; hin_sq = 0; hesc = 0
            for (hi = 1; hi <= length(line); hi++) {
              hch = substr(line, hi, 1)
              if (hin_dq) {
                if (hesc) { hesc = 0; continue }
                if (hch == BS) { hesc = 1; continue }
                if (hch == DQ) hin_dq = 0
              } else if (hin_sq) {
                if (hch == SQ) hin_sq = 0
              } else {
                if (hch == DQ) hin_dq = 1
                else if (hch == SQ) hin_sq = 1
                else if (hch == "#") { cpos = hi; break }
              }
            }
            if (cpos > 0 && !check_comment_ctrl(line, cpos + 1)) exit 1
          }
          hkey = canonical_path(hparts, hcnt)
          # Check parents are not scalars or inline tables
          parent = ""
          for (p = 1; p < hcnt; p++) {
            parent = (p == 1) ? hparts[p] : (parent US hparts[p])
            if (parent in key_kind && key_kind[parent] != "dotted") { bad = 1; exit 1 }
          }
          if (hparts["is_arr"]) {
            if (hkey in key_kind || hkey in table_explicit) { bad = 1; exit 1 }
            clear_descendants(table_explicit, hkey)
            clear_descendants(table_array, hkey)
            clear_descendants(key_kind, hkey)
            table_array[hkey] = 1
          } else {
            if (hkey in table_explicit || hkey in table_array || (hkey in key_kind)) { bad = 1; exit 1 }
            table_explicit[hkey] = 1
          }
          cur_table = hkey
          next
        }

        # Key-value assignment
        delete kparts
        kcnt = parse_key_path(line, kparts)
        if (kcnt == 0) { bad = 1; exit 1 }
        eq_pos = kparts["eq_pos"]
        val_rest = substr(line, eq_pos)
        if (val_rest ~ /^[ \t]*(#.*)?$/) { bad = 1; exit 1 }
        trimmed_val = val_rest
        sub(/^[ \t]+/, "", trimmed_val)
        vkind = "scalar"
        if (substr(trimmed_val, 1, 1) == "{") vkind = "inline"
        else if (substr(trimmed_val, 1, 1) == "[") vkind = "array"
        if (!check_and_record_key(cur_table, kparts, kcnt, vkind)) exit 1
        scan_value_chars(line, eq_pos)
        if (bad) exit 1
      }
      END {
        if (bad || in_dq || in_sq || in_dq1 || in_sq1 || length(stack) != 0) exit 1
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

  # Collapse leading/trailing blank lines and collapse 2+ consecutive blank lines into 1,
  # preserving all blank & whitespace-only lines INSIDE TOML multiline strings (LC_ALL=C).
  normalize_blank_lines() {
    local src="$1"
    local dst="$2"
    LC_ALL=C awk "${TOML_AWK_LIB}"'
      BEGIN {
        init_toml()
        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
        seen_non_empty = 0
        pending_blank = 0
      }
      {
        line = $0
        in_ml = (st["in_dq"] || st["in_sq"])
        if (in_ml) {
          print line
          scan_toml_state(line, st)
          next
        }
        if (line ~ /^[ \t\r]*$/) {
          if (seen_non_empty) pending_blank = 1
        } else {
          if (pending_blank) {
            print ""
            pending_blank = 0
          }
          print line
          seen_non_empty = 1
        }
        scan_toml_state(line, st)
      }
    ' "$src" > "$dst"
  }

  # Helper: check flag line in flag file generated by strip_apicloud_toml
  has_flag() {
    local flag_file="$1"
    local name="$2"
    [ -n "$flag_file" ] && [ -s "$flag_file" ] && grep -qx "${name}=1" "$flag_file" 2>/dev/null
  }

  # Full TOML-1.0-aware splitter (BSD awk & GNU awk compatible):
  # - Rejects NUL-containing binary files (exit 3) (Fuzz P1)
  # - Fails closed (exit 2) on unclosed quotes/brackets/braces at EOF (R2-154)
  # - Handles unicode-escaped headers/keys (`[model_providers."Open\u0041I"]`, `"\u006dodel"`)
  # - Handles parent table `[model_providers]` containing `OpenAI.*` / `OpenAI = { ... }`
  # - Handles top-level `model_providers = { ... }` inline tables (strips pure-OpenAI; fails exit 4 if extending inline table in write mode)
  # - Write mode strips legacy top-level `profile` & idempotently comments out non-empty reserved `[model_providers.openai]`
  strip_apicloud_toml() {
    local src_file="$1"
    local out_top="$2"
    local out_sections="$3"
    local mode="${4:-write}"
    local out_flags="${5:-}"
    : > "$out_top" || return 1
    : > "$out_sections" || return 1
    if [ -n "$out_flags" ]; then
      : > "$out_flags" || return 1
    fi
    if [ ! -f "$src_file" ]; then
      return 0
    fi
    if has_nul_bytes "$src_file"; then
      return 3
    fi

    # Restore-mode pre-scan with full multiline string & bracket state machine (R2-081, R2-084)
    local preserve_user_model="0"
    if [ "$mode" = "restore" ]; then
      preserve_user_model="$(LC_ALL=C awk "${TOML_AWK_LIB}"'
        BEGIN {
          init_toml()
          in_sec = 0; found_non_openai = 0
          st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
        }
        {
          line = $0
          if (NR == 1) sub(/^\357\273\277/, "", line)
          sub(/\r$/, "", line)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            delete hparts
            if (parse_table_header(line, hparts) > 0) {
              in_sec = 1
            } else if (!in_sec) {
              delete kparts
              kcnt = parse_key_path(line, kparts)
              if (kcnt == 1 && kparts[1] == "model_provider") {
                delete mp_res
                if (!parse_toml_string_value(line, kparts["eq_pos"], mp_res) || mp_res["val"] != "OpenAI") {
                  found_non_openai = 1
                }
              }
            }
          }
          scan_toml_state(line, st)
        }
        END { print found_non_openai }
      ' "$src_file")" || return 1
    fi

    local strip_catalog="0"
    local strip_profile="0"
    local disable_reserved="0"
    if [ "$mode" = "write" ]; then
      strip_catalog="1"
      strip_profile="1"
      disable_reserved="1"
    fi

    OUT_TOP="$out_top" OUT_SEC="$out_sections" PRESERVE_MODEL="$preserve_user_model" \
      STRIP_CATALOG="$strip_catalog" STRIP_PROFILE="$strip_profile" DISABLE_RESERVED="$disable_reserved" \
      MODE="$mode" OUT_FLAGS="$out_flags" LC_ALL=C awk "${TOML_AWK_LIB}"'
      function set_flag(name) {
        flags[name] = 1
      }

      function is_managed_top_key(kparts, kcnt) {
        if (kcnt == 1) {
          if (preserve_model == "0" && (kparts[1] == "model_provider" || kparts[1] == "model" || kparts[1] == "model_reasoning_effort")) {
            return 1
          }
          if (strip_catalog == "1" && kparts[1] == "model_catalog_json") {
            set_flag("CATALOG")
            return 1
          }
          if (strip_profile == "1" && kparts[1] == "profile") {
            set_flag("PROFILE")
            return 1
          }
        }
        if (is_openai_provider_parts(kparts, kcnt)) {
          set_flag("APICLOUD_TRACE")
          return 1
        }
        return 0
      }

      # Split top-level entries of an inline table body `{ ... }` into arr[1..cnt] (raw text trimmed).
      # Returns -1 if malformed (unclosed quote/brace).
      function split_inline_entries(raw, out_arr,    n, i, start, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cnt, seg, inner_start, inner_end) {
        n = length(raw)
        inner_start = 1
        while (inner_start <= n && (substr(raw, inner_start, 1) == " " || substr(raw, inner_start, 1) == TAB || substr(raw, inner_start, 1) == "\n")) inner_start++
        if (inner_start > n || substr(raw, inner_start, 1) != "{") return -1
        inner_end = n
        while (inner_end >= inner_start && (substr(raw, inner_end, 1) == " " || substr(raw, inner_end, 1) == TAB || substr(raw, inner_end, 1) == "\n")) inner_end--
        if (substr(raw, inner_end, 1) != "}") return -1

        i = inner_start + 1
        start = i
        cnt = 0
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
        while (i < inner_end) {
          ch = substr(raw, i, 1)
          tri = (i + 2 < inner_end) ? substr(raw, i, 3) : ""
          if (idq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { esc = 1; i++; continue }
            if (tri == TRI_DQ) {
              qrun = 0
              while (i + qrun < inner_end && substr(raw, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (isq) {
            if (tri == TRI_SQ) {
              qrun = 0
              while (i + qrun < inner_end && substr(raw, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (idq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { esc = 1; i++; continue }
            if (ch == DQ) idq1 = 0
            i++; continue
          }
          if (isq1) {
            if (ch == SQ) isq1 = 0
            i++; continue
          }
          if (ch == "#") {
            while (i < inner_end && substr(raw, i, 1) != "\n") i++
            continue
          }
          if (tri == TRI_DQ) { idq = 1; i += 3; continue }
          if (tri == TRI_SQ) { isq = 1; i += 3; continue }
          if (ch == DQ) { idq1 = 1; i++; continue }
          if (ch == SQ) { isq1 = 1; i++; continue }
          if (ch == "[") { bd++; i++; continue }
          if (ch == "]") { bd--; i++; continue }
          if (ch == "{") { cd++; i++; continue }
          if (ch == "}") { cd--; i++; continue }
          if (ch == "," && bd == 0 && cd == 0) {
            seg = substr(raw, start, i - start)
            gsub(/^[ \t\n]+|[ \t\n]+$/, "", seg)
            if (seg != "") { cnt++; out_arr[cnt] = seg }
            start = i + 1
          }
          i++
        }
        if (idq || isq || idq1 || isq1 || bd != 0 || cd != 0) return -1
        seg = substr(raw, start, inner_end - start)
        gsub(/^[ \t\n]+|[ \t\n]+$/, "", seg)
        if (seg != "") { cnt++; out_arr[cnt] = seg }
        return cnt
      }

      function strip_leading_comment_lines(s,    lines, ln, j, out) {
        ln = split(s, lines, "\n")
        out = ""
        for (j = 1; j <= ln; j++) {
          if (lines[j] ~ /^[ \t]*(#.*)?$/) continue
          out = (out == "") ? lines[j] : (out "\n" lines[j])
        }
        return out
      }

      # Find the closing `}` matching the opening `{` at position 1 of s (quote/comment/brace-aware).
      function find_matching_brace(s,    n, i, ch, tri, idq, isq, idq1, isq1, esc, cd, qrun, close_cnt) {
        n = length(s)
        if (n == 0 || substr(s, 1, 1) != "{") return 0
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; cd = 0
        i = 1
        while (i <= n) {
          ch = substr(s, i, 1)
          tri = (i + 2 <= n) ? substr(s, i, 3) : ""
          if (idq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { esc = 1; i++; continue }
            if (tri == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(s, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (isq) {
            if (tri == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(s, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (idq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { esc = 1; i++; continue }
            if (ch == DQ) idq1 = 0
            i++; continue
          }
          if (isq1) {
            if (ch == SQ) isq1 = 0
            i++; continue
          }
          if (ch == "#") {
            while (i <= n && substr(s, i, 1) != "\n") i++
            continue
          }
          if (tri == TRI_DQ) { idq = 1; i += 3; continue }
          if (tri == TRI_SQ) { isq = 1; i += 3; continue }
          if (ch == DQ) { idq1 = 1; i++; continue }
          if (ch == SQ) { isq1 = 1; i++; continue }
          if (ch == "{") { cd++; i++; continue }
          if (ch == "}") {
            cd--
            if (cd == 0) return i
            i++; continue
          }
          i++
        }
        return 0
      }

      function handle_inline_model_providers(full_stmt,    eq_parts, ekcnt, val_raw, comment_tail, cpos, entries, ecnt, e, cleaned_entry, ep, epcnt, has_openai, has_other, kept_entries, kept_cnt, use_ml, rebuilt, j) {
        ekcnt = parse_key_path(full_stmt, eq_parts)
        if (ekcnt != 1) return 4
        val_raw = substr(full_stmt, eq_parts["eq_pos"])
        sub(/^[ \t]+/, "", val_raw)
        if (substr(val_raw, 1, 1) != "{") return 4
        # Forward quote/comment/brace-aware scan so `}` inside a trailing `# comment` is ignored
        cpos = find_matching_brace(val_raw)
        if (cpos < 1) return 4
        comment_tail = substr(val_raw, cpos + 1)
        val_raw = substr(val_raw, 1, cpos)
        if (!(comment_tail ~ /^[ \t]*(#.*)?$/)) return 4

        delete entries
        ecnt = split_inline_entries(val_raw, entries)
        if (ecnt < 0) return 4

        has_openai = 0; has_other = 0; kept_cnt = 0
        delete kept_entries
        for (e = 1; e <= ecnt; e++) {
          cleaned_entry = strip_leading_comment_lines(entries[e])
          delete ep
          epcnt = parse_key_path(cleaned_entry, ep)
          if (epcnt == 0) return 4
          if (ep[1] == "OpenAI") {
            has_openai = 1
            set_flag("APICLOUD_TRACE")
          } else {
            has_other = 1
            kept_cnt++
            kept_entries[kept_cnt] = entries[e]
          }
        }

        if (mode == "write") {
          if (!has_other) {
            # Empty or OpenAI-only inline table -> safe to drop completely before emitting [model_providers.OpenAI]
            return 0
          }
          # TOML 1.0 forbids extending a top-level inline table with [model_providers.OpenAI]
          return 4
        }

        # Restore mode
        if (!has_openai) {
          print full_stmt >> top_file
          return 0
        }
        if (kept_cnt == 0) {
          return 0
        }
        use_ml = 0
        for (j = 1; j <= kept_cnt; j++) {
          if (index(kept_entries[j], "\n") > 0 || has_unquoted_hash(kept_entries[j])) {
            use_ml = 1
            break
          }
        }
        if (use_ml) {
          # Strict TOML 1.0 forbids newlines inside inline tables (Python 3.11+ tomllib rejects them).
          # Expand kept entries cleanly under a standard [model_providers] table header in sec_file.
          print "[model_providers]" comment_tail >> sec_file
          for (j = 1; j <= kept_cnt; j++) {
            print kept_entries[j] >> sec_file
          }
        } else {
          rebuilt = "model_providers = { "
          for (j = 1; j <= kept_cnt; j++) {
            if (j > 1) rebuilt = rebuilt ", "
            rebuilt = rebuilt kept_entries[j]
          }
          rebuilt = rebuilt " }" comment_tail
          print rebuilt >> top_file
        }
        return 0
      }

      function has_unquoted_hash(s,    n, i, ch, tri, idq, isq, idq1, isq1, esc, qrun, close_cnt) {
        n = length(s); i = 1
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0
        while (i <= n) {
          ch = substr(s, i, 1)
          tri = (i + 2 <= n) ? substr(s, i, 3) : ""
          if (idq) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { if (substr(s, i + 1, 1) != "\n") esc = 1; i++; continue }
            if (tri == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(s, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (isq) {
            if (tri == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(s, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; i += close_cnt; continue
            }
            i++; continue
          }
          if (idq1) {
            if (esc) { esc = 0; i++; continue }
            if (ch == BS) { esc = 1; i++; continue }
            if (ch == DQ) idq1 = 0
            i++; continue
          }
          if (isq1) {
            if (ch == SQ) isq1 = 0
            i++; continue
          }
          if (ch == "#") return 1
          if (tri == TRI_DQ) { idq = 1; i += 3; continue }
          if (tri == TRI_SQ) { isq = 1; i += 3; continue }
          if (ch == DQ) { idq1 = 1; i++; continue }
          if (ch == SQ) { isq1 = 1; i++; continue }
          i++
        }
        return 0
      }

      function flush_mp_buffer(    j) {
        if (!in_mp_parent) return
        if (mp_has_content) {
          print mp_header >> sec_file
          for (j = 1; j <= mp_cnt; j++) {
            print mp_lines[j] >> sec_file
          }
        }
        in_mp_parent = 0
        mp_header = ""
        mp_cnt = 0
        mp_has_content = 0
        delete mp_lines
      }

      function flush_res_buffer(    j, should_comment, l) {
        if (!in_res_openai) return
        should_comment = (res_is_sub || res_has_kv)
        if (should_comment) {
          set_flag("RESERVED_OPENAI")
          if (!is_reserved_openai_comment(res_header)) {
            print "# [APICloud disabled reserved openai] " res_header >> sec_file
          } else {
            print res_header >> sec_file
          }
          for (j = 1; j <= res_cnt; j++) {
            l = res_lines[j]
            if (l ~ /^[ \t]*$/ || is_reserved_openai_comment(l)) {
              print l >> sec_file
            } else {
              print "# [APICloud disabled reserved openai] " l >> sec_file
            }
          }
        } else {
          print res_header >> sec_file
          for (j = 1; j <= res_cnt; j++) {
            print res_lines[j] >> sec_file
          }
        }
        in_res_openai = 0
        res_header = ""
        res_cnt = 0
        res_is_sub = 0
        res_has_kv = 0
        delete res_lines
      }

      BEGIN {
        init_toml()
        top_file = ENVIRON["OUT_TOP"]
        sec_file = ENVIRON["OUT_SEC"]
        preserve_model = ENVIRON["PRESERVE_MODEL"]
        strip_catalog = ENVIRON["STRIP_CATALOG"]
        strip_profile = ENVIRON["STRIP_PROFILE"]
        disable_reserved = ENVIRON["DISABLE_RESERVED"]
        mode = ENVIRON["MODE"]
        out_flags = ENVIRON["OUT_FLAGS"]

        in_section = 0
        skip_openai = 0
        skip_managed_value = 0
        comment_reserved_value = 0
        in_inline_mp = 0
        inline_mp_buf = ""
        inline_err = 0

        in_mp_parent = 0
        mp_header = ""
        mp_cnt = 0
        mp_has_content = 0

        in_res_openai = 0
        res_header = ""
        res_cnt = 0
        res_is_sub = 0
        res_has_kv = 0

        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        in_ml = (st["in_dq"] || st["in_sq"])

        # Finish collecting multiline top-level `model_providers = { ... }`
        if (in_inline_mp) {
          inline_mp_buf = inline_mp_buf "\n" line
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            in_inline_mp = 0
            inline_err = handle_inline_model_providers(inline_mp_buf)
            inline_mp_buf = ""
            if (inline_err != 0) exit inline_err
          }
          next
        }

        # Consume multiline managed or parent-OpenAI value until closed
        if (skip_managed_value) {
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            skip_managed_value = 0
          }
          next
        }

        # Comment out continuation lines of top-level reserved `model_providers.openai.* = ...`
        if (comment_reserved_value) {
          if (line ~ /^[ \t]*$/ || is_reserved_openai_comment(line)) {
            if (in_mp_parent) { mp_cnt++; mp_lines[mp_cnt] = line; if (line !~ /^[ \t]*$/) mp_has_content = 1 }
            else if (in_section == 0) print line >> top_file
            else print line >> sec_file
          } else {
            if (in_mp_parent) { mp_cnt++; mp_lines[mp_cnt] = "# [APICloud disabled reserved openai] " line; mp_has_content = 1 }
            else if (in_section == 0) print "# [APICloud disabled reserved openai] " line >> top_file
            else print "# [APICloud disabled reserved openai] " line >> sec_file
          }
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            comment_reserved_value = 0
          }
          next
        }

        # Table header boundary
        if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
          delete hdr_parts
          hdr_cnt = parse_table_header(line, hdr_parts)
          if (hdr_cnt > 0) {
            flush_mp_buffer()
            flush_res_buffer()
            saw_res_comment = 0
            in_section = 1
            if (is_openai_provider_parts(hdr_parts, hdr_cnt)) {
              set_flag("APICLOUD_TRACE")
              skip_openai = 1
            } else if (!hdr_parts["is_arr"] && hdr_cnt == 1 && hdr_parts[1] == "model_providers") {
              skip_openai = 0
              in_mp_parent = 1
              mp_header = line
              mp_cnt = 0
              mp_has_content = 0
            } else if (disable_reserved == "1" && is_reserved_openai_lower_parts(hdr_parts, hdr_cnt)) {
              skip_openai = 0
              in_res_openai = 1
              res_header = line
              res_cnt = 0
              res_is_sub = (hdr_cnt >= 3 || hdr_parts["is_arr"]) ? 1 : 0
              res_has_kv = 0
            } else {
              skip_openai = 0
              print line >> sec_file
            }
            next
          }
        }

        if (skip_openai == 1) {
          if (!in_ml && st["bracket"] == 0 && st["brace"] == 0 && is_reserved_openai_comment(line)) {
            print line >> sec_file
            saw_res_comment = 1
          } else if (saw_res_comment && !in_ml && st["bracket"] == 0 && st["brace"] == 0 && line ~ /^[ \t]*$/) {
            print line >> sec_file
          } else {
            saw_res_comment = 0
            scan_toml_state(line, st)
          }
          next
        }

        if (in_mp_parent) {
          if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
            delete mpk
            mpk_cnt = parse_key_path(line, mpk)
            if (mpk_cnt >= 1 && mpk[1] == "OpenAI") {
              set_flag("APICLOUD_TRACE")
              scan_toml_state(line, st)
              if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                skip_managed_value = 1
              }
              next
            }
            if (disable_reserved == "1" && mpk_cnt >= 1 && mpk[1] == "openai") {
              set_flag("RESERVED_OPENAI")
              mp_cnt++; mp_lines[mp_cnt] = "# [APICloud disabled reserved openai] " line
              mp_has_content = 1
              scan_toml_state(line, st)
              if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                comment_reserved_value = 1
              }
              next
            }
          }
          mp_cnt++; mp_lines[mp_cnt] = line
          if (line !~ /^[ \t]*$/) mp_has_content = 1
          scan_toml_state(line, st)
          next
        }

        if (in_res_openai) {
          res_cnt++; res_lines[res_cnt] = line
          if (!in_ml && st["bracket"] == 0 && st["brace"] == 0 && !(line ~ /^[ \t]*(#.*)?$/)) {
            res_has_kv = 1
          }
          scan_toml_state(line, st)
          next
        }

        if (in_section == 0) {
          if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
            if (is_managed_comment(line)) {
              set_flag("APICLOUD_TRACE")
              next
            }
            delete key_parts
            kcnt = parse_key_path(line, key_parts)
            if (kcnt == 1 && key_parts[1] == "model_providers") {
              vstart = substr(line, key_parts["eq_pos"])
              sub(/^[ \t]+/, "", vstart)
              if (substr(vstart, 1, 1) == "{") {
                scan_toml_state(line, st)
                if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                  in_inline_mp = 1
                  inline_mp_buf = line
                } else {
                  inline_err = handle_inline_model_providers(line)
                  if (inline_err != 0) exit inline_err
                }
                next
              }
            }
            if (kcnt == 1 && key_parts[1] == "model_provider") {
              delete mv_res
              if (parse_toml_string_value(line, key_parts["eq_pos"], mv_res) && mv_res["val"] == "OpenAI") {
                set_flag("APICLOUD_TRACE")
              }
            }
            if (disable_reserved == "1" && is_reserved_openai_lower_parts(key_parts, kcnt)) {
              set_flag("RESERVED_OPENAI")
              print "# [APICloud disabled reserved openai] " line >> top_file
              scan_toml_state(line, st)
              if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                comment_reserved_value = 1
              }
              next
            }
            if (kcnt > 0 && is_managed_top_key(key_parts, kcnt)) {
              scan_toml_state(line, st)
              if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                skip_managed_value = 1
              }
              next
            }
          }
          print line >> top_file
        } else {
          print line >> sec_file
        }

        scan_toml_state(line, st)
      }
      END {
        if (in_inline_mp || st["in_dq"] || st["in_sq"] || st["bracket"] != 0 || st["brace"] != 0) {
          exit 2
        }
        flush_mp_buffer()
        flush_res_buffer()
        if (out_flags != "") {
          for (f in flags) {
            print f "=1" >> out_flags
          }
        }
      }
    ' "$src_file"
  }

  # Classify auth.json login mode without ever printing secrets (chatgpt | api | unknown).
  detect_auth_json_mode() {
    local auth_file="$1"
    [ -f "$auth_file" ] && [ -r "$auth_file" ] || { printf 'unknown'; return 0; }
    if command -v python3 >/dev/null 2>&1; then
      python3 - "$auth_file" <<'PY' 2>/dev/null || printf 'unknown'
import json, sys
try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        data = json.load(f)
except Exception:
    print("unknown")
    sys.exit(0)
if not isinstance(data, dict):
    print("unknown")
elif isinstance(data.get("tokens"), dict) and len(data["tokens"]) > 0:
    print("chatgpt")
elif isinstance(data.get("OPENAI_API_KEY"), str) and data["OPENAI_API_KEY"].strip():
    print("api")
else:
    print("unknown")
PY
      return 0
    fi
    local flat_auth=""
    flat_auth="$(head -c 65536 -- "$auth_file" 2>/dev/null | LC_ALL=C tr '\r\n\000' '   ' || true)"
    if printf '%s' "$flat_auth" | LC_ALL=C grep -qE '"tokens"[[:space:]]*:[[:space:]]*\{[[:space:]]*"'; then
      printf 'chatgpt'
    elif printf '%s' "$flat_auth" | LC_ALL=C grep -qE '"OPENAI_API_KEY"[[:space:]]*:[[:space:]]*"[^"]*[^"[:space:]][^"]*"'; then
      printf 'api'
    else
      printf 'unknown'
    fi
  }

  # Non-destructive compatibility scan on merged config.toml & CODEX_DIR (write mode only).
  warn_codex_conflicts() {
    local merged_file="$1"
    local findings=""
    findings="$(LC_ALL=C awk "${TOML_AWK_LIB}"'
      function track_pid(pid) {
        if (pid == "" || pid == "OpenAI") return
        if (!(pid in seen_pid)) {
          seen_pid[pid] = 1
          pid_cnt++
          pid_list[pid_cnt] = pid
        }
      }
      function add_bad_key(map, pid, kname) {
        if (pid in map && map[pid] != "") {
          if (index("," map[pid] ",", "," kname ",") == 0) {
            map[pid] = map[pid] "," kname
          }
        } else {
          map[pid] = kname
        }
      }
      function is_bedrock_pid(pid) {
        return (pid == "amazon-bedrock" || pid == "amazon-bedrock-runtime")
      }
      function is_reserved_id(pid) {
        return (pid == "ollama" || pid == "lmstudio" || is_bedrock_pid(pid) || pid == "gcp")
      }
      function check_bedrock_key(pid, k1, k2) {
        if (k1 != "base_url" && k1 != "auth" && k1 != "http_headers" && k1 != "aws") {
          add_bad_key(bedrock_bad, pid, k1)
        } else if (k1 == "aws" && k2 != "" && k2 != "profile" && k2 != "region" && k2 != "credential_export" && k2 != "auth_refresh") {
          add_bad_key(bedrock_bad, pid, "aws." k2)
        }
      }
      function check_gcp_key(pid, k1) {
        if (k1 != "base_url" && k1 != "auth" && k1 != "http_headers" && k1 != "project_id" && k1 != "location" && k1 != "credential_file") {
          add_bad_key(gcp_bad, pid, k1)
        }
      }
      function is_empty_ml_or_single_cmd(raw_val,    s, q, close_pos, inner, c_res) {
        s = raw_val
        sub(/^[ \t\n]+/, "", s)
        sub(/[ \t\n]+$/, "", s)
        if (substr(s, 1, 3) == TRI_DQ || substr(s, 1, 3) == TRI_SQ) {
          q = substr(s, 1, 3)
          inner = substr(s, 4)
          close_pos = index(inner, q)
          if (close_pos > 0) {
            inner = substr(inner, 1, close_pos - 1)
            # Strip escaped whitespace inside """...""" (\t, \r, \n, line-ending \)
            if (q == TRI_DQ) {
              gsub(/\\[trn \t\n]/, "", inner)
            }
            if (inner ~ /^[ \t\r\n]*$/) return 1
          }
          return 0
        }
        delete c_res
        if (parse_toml_string_value(s, 1, c_res)) {
          if (c_res["val"] ~ /^[ \t\r\n]*$/) return 1
        }
        return 0
      }

      function check_inline_auth_cmd(pid, raw_val,    n, i, ch, tri, ep, ecnt, vstart, val_end, bd, cd, idq, isq, idq1, isq1, esc, qrun, close_cnt, val_slice) {
        n = length(raw_val)
        i = 1
        while (i <= n && (substr(raw_val, i, 1) == " " || substr(raw_val, i, 1) == TAB || substr(raw_val, i, 1) == "\n")) i++
        if (i > n || substr(raw_val, i, 1) != "{") return
        i++
        while (i <= n) {
          while (i <= n && (substr(raw_val, i, 1) == " " || substr(raw_val, i, 1) == TAB || substr(raw_val, i, 1) == "\n")) i++
          if (i > n) return
          ch = substr(raw_val, i, 1)
          if (ch == "}") return
          if (ch == "#") {
            while (i <= n && substr(raw_val, i, 1) != "\n") i++
            continue
          }
          delete ep
          ecnt = parse_toml_key_segments(raw_val, i, "key", ep)
          if (ecnt == 0) return
          vstart = ep["eq_pos"]
          # Scan this entry value to the next top-level `,` or `}`
          i = vstart; bd = 0; cd = 0; idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0
          while (i <= n) {
            ch = substr(raw_val, i, 1)
            tri = (i + 2 <= n) ? substr(raw_val, i, 3) : ""
            if (idq) {
              if (esc) { esc = 0; i++; continue }
              if (ch == BS) { if (substr(raw_val, i + 1, 1) != "\n") esc = 1; i++; continue }
              if (tri == TRI_DQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_val, i + qrun, 1) == DQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                idq = 0; i += close_cnt; continue
              }
              i++; continue
            }
            if (isq) {
              if (tri == TRI_SQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_val, i + qrun, 1) == SQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                isq = 0; i += close_cnt; continue
              }
              i++; continue
            }
            if (idq1) {
              if (esc) { esc = 0; i++; continue }
              if (ch == BS) { esc = 1; i++; continue }
              if (ch == DQ) idq1 = 0
              i++; continue
            }
            if (isq1) {
              if (ch == SQ) isq1 = 0
              i++; continue
            }
            if (ch == "#") {
              while (i <= n && substr(raw_val, i, 1) != "\n") i++
              continue
            }
            if (tri == TRI_DQ) { idq = 1; i += 3; continue }
            if (tri == TRI_SQ) { isq = 1; i += 3; continue }
            if (ch == DQ) { idq1 = 1; i++; continue }
            if (ch == SQ) { isq1 = 1; i++; continue }
            if (ch == "[") { bd++; i++; continue }
            if (ch == "]") { bd--; i++; continue }
            if (ch == "{") { cd++; i++; continue }
            if (ch == "}") {
              if (bd == 0 && cd == 0) break
              cd--; i++; continue
            }
            if (ch == "," && bd == 0 && cd == 0) break
            i++
          }
          val_end = i - 1
          if (ecnt == 1 && ep[1] == "command") {
            val_slice = substr(raw_val, vstart, val_end - vstart + 1)
            if (is_empty_ml_or_single_cmd(val_slice)) empty_auth_cmd[pid] = 1
          }
          if (i <= n && substr(raw_val, i, 1) == ",") i++
        }
      }
      function check_provider_key(pid, kparts, kcnt, eq_pos, line,    k1, k2, nv_res, wv_res, cv_res, raw_v) {
        k1 = kparts[1]
        k2 = (kcnt >= 2) ? kparts[2] : ""
        if (is_bedrock_pid(pid)) {
          if (cur_sub == "") check_bedrock_key(pid, k1, k2)
          else if (cur_sub == "aws") check_bedrock_key(pid, "aws", k1)
        }
        if (pid == "gcp" && cur_sub == "") check_gcp_key(pid, k1)
        if (kcnt == 1 && k1 == "name" && cur_sub == "") {
          delete nv_res
          if (parse_toml_string_value(line, eq_pos, nv_res)) {
            if (nv_res["val"] !~ /^[ \t\r\n]*$/) has_name[pid] = 1
          } else {
            has_name[pid] = 1
          }
        } else if (kcnt == 1 && k1 == "wire_api" && cur_sub == "") {
          delete wv_res
          if (parse_toml_string_value(line, eq_pos, wv_res)) {
            if (wv_res["val"] != "responses") bad_wire[pid] = wv_res["val"]
          } else {
            raw_v = substr(line, eq_pos)
            sub(/^[ \t]+/, "", raw_v); sub(/[ \t]*(#.*)?$/, "", raw_v)
            if (raw_v != "") bad_wire[pid] = raw_v
          }
        } else if (k1 == "aws" && cur_sub == "") {
          has_aws[pid] = 1
        } else if (k1 == "auth" && cur_sub == "") {
          has_auth[pid] = 1
          if (k2 == "command") {
            raw_v = substr(line, eq_pos)
            sub(/^[ \t]+/, "", raw_v)
            if (substr(raw_v, 1, 3) == TRI_DQ || substr(raw_v, 1, 3) == TRI_SQ) {
              scan_toml_state(line, st); auth_scanned = 1
              if (st["in_dq"] || st["in_sq"]) {
                in_inline_auth = 2; inline_auth_pid = pid; inline_auth_buf = raw_v
              } else if (is_empty_ml_or_single_cmd(raw_v)) {
                empty_auth_cmd[pid] = 1
              }
            } else if (is_empty_ml_or_single_cmd(raw_v)) {
              empty_auth_cmd[pid] = 1
            }
          } else if (kcnt == 1) {
            raw_v = substr(line, eq_pos)
            sub(/^[ \t]+/, "", raw_v)
            if (substr(raw_v, 1, 1) == "{") {
              # Check whether inline auth = { ... } closes on this line or spans multiple lines
              scan_toml_state(line, st)
              if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                in_inline_auth = 1
                inline_auth_pid = pid
                inline_auth_buf = raw_v
                auth_scanned = 1
              } else {
                check_inline_auth_cmd(pid, raw_v)
                auth_scanned = 1
              }
            }
          }
        } else if (kcnt == 1 && k1 == "command" && cur_sub == "auth") {
          raw_v = substr(line, eq_pos)
          sub(/^[ \t]+/, "", raw_v)
          if (substr(raw_v, 1, 3) == TRI_DQ || substr(raw_v, 1, 3) == TRI_SQ) {
            scan_toml_state(line, st); auth_scanned = 1
            if (st["in_dq"] || st["in_sq"]) {
              in_inline_auth = 2; inline_auth_pid = pid; inline_auth_buf = raw_v
            } else if (is_empty_ml_or_single_cmd(raw_v)) {
              empty_auth_cmd[pid] = 1
            }
          } else if (is_empty_ml_or_single_cmd(raw_v)) {
            empty_auth_cmd[pid] = 1
          }
        } else if (kcnt == 1 && k1 == "env_key" && cur_sub == "") {
          has_env_key[pid] = 1
        } else if (kcnt == 1 && k1 == "experimental_bearer_token" && cur_sub == "") {
          has_bearer[pid] = 1
        } else if (kcnt == 1 && k1 == "requires_openai_auth" && cur_sub == "") {
          raw_v = substr(line, eq_pos)
          sub(/^[ \t]+/, "", raw_v); sub(/[ \t]*(#.*)?$/, "", raw_v)
          if (raw_v == "true") has_req_oai_auth[pid] = 1
        }
      }
      BEGIN {
        init_toml()
        in_sec = 0; cur_pid = ""; cur_sub = ""; pid_cnt = 0
        in_inline_auth = 0; inline_auth_pid = ""; inline_auth_buf = ""; auth_scanned = 0
        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        auth_scanned = 0
        if (in_inline_auth) {
          inline_auth_buf = inline_auth_buf "\n" line
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            if (in_inline_auth == 1) check_inline_auth_cmd(inline_auth_pid, inline_auth_buf)
            else if (is_empty_ml_or_single_cmd(inline_auth_buf)) empty_auth_cmd[inline_auth_pid] = 1
            in_inline_auth = 0
            inline_auth_pid = ""
            inline_auth_buf = ""
          }
          next
        }
        in_ml = (st["in_dq"] || st["in_sq"])
        if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
          delete hparts
          hcnt = parse_table_header(line, hparts)
          if (hcnt > 0) {
            in_sec = 1; cur_pid = ""; cur_sub = ""
            if (hcnt >= 2 && hparts[1] == "model_providers" && hparts[2] != "OpenAI") {
              cur_pid = hparts[2]
              track_pid(cur_pid)
              if (hcnt == 2 && !hparts["is_arr"]) {
                has_exact_table[cur_pid] = 1
              } else if (hcnt >= 3) {
                has_kv[cur_pid] = 1
                cur_sub = hparts[3]
                if (cur_sub == "aws") has_aws[cur_pid] = 1
                if (cur_sub == "auth") has_auth[cur_pid] = 1
                if (is_bedrock_pid(cur_pid)) check_bedrock_key(cur_pid, hparts[3], (hcnt >= 4) ? hparts[4] : "")
                if (cur_pid == "gcp") check_gcp_key(cur_pid, hparts[3])
              }
            }
            next
          }
          if (!in_sec) {
            delete kparts
            kcnt = parse_key_path(line, kparts)
            if (kcnt == 1 && kparts[1] == "forced_login_method") {
              delete fl_res
              if (parse_toml_string_value(line, kparts["eq_pos"], fl_res)) {
                print "FORCED_LOGIN:" fl_res["val"]
              } else {
                fv = substr(line, kparts["eq_pos"])
                sub(/^[ \t]+/, "", fv); sub(/[ \t]*(#.*)?$/, "", fv)
                print "FORCED_LOGIN:" fv
              }
            } else if (kcnt == 1 && kparts[1] == "forced_chatgpt_workspace_id") {
              print "FORCED_WORKSPACE:1"
            } else if (kcnt == 1 && kparts[1] == "model_instructions_file") {
              print "MODEL_INSTRUCTIONS:1"
            }
          } else if (cur_pid != "") {
            if (!(line ~ /^[ \t]*(#.*)?$/)) has_kv[cur_pid] = 1
            delete kparts
            kcnt = parse_key_path(line, kparts)
            if (kcnt > 0) {
              check_provider_key(cur_pid, kparts, kcnt, kparts["eq_pos"], line)
            }
          }
        }
        if (!auth_scanned) scan_toml_state(line, st)
      }
      END {
        for (i = 1; i <= pid_cnt; i++) {
          pid = pid_list[i]
          if ((pid == "ollama" || pid == "lmstudio") && has_kv[pid]) {
            print "RESERVED_BLOCK:" pid
          }
          if (pid in bedrock_bad) {
            print "RESERVED_BAD_OVERRIDE:" pid ":" bedrock_bad[pid]
          }
          if (pid in gcp_bad) {
            print "RESERVED_BAD_OVERRIDE:" pid ":" gcp_bad[pid]
          }
          if (pid in bad_wire) {
            if (bad_wire[pid] == "chat") print "CHAT_WIRE:" pid
            else print "BAD_WIRE:" pid ":" bad_wire[pid]
          }
          if (has_aws[pid] && !is_bedrock_pid(pid)) {
            print "AWS_UNSUPPORTED:" pid
          }
          if (empty_auth_cmd[pid]) {
            print "EMPTY_AUTH_CMD:" pid
          }
          if (has_auth[pid] && (has_env_key[pid] || has_bearer[pid] || has_req_oai_auth[pid])) {
            combos = ""
            if (has_env_key[pid]) combos = combos (combos == "" ? "" : "/") "env_key"
            if (has_bearer[pid]) combos = combos (combos == "" ? "" : "/") "experimental_bearer_token"
            if (has_req_oai_auth[pid]) combos = combos (combos == "" ? "" : "/") "requires_openai_auth=true"
            print "AUTH_COMBO:" pid ":" combos
          }
          if (has_exact_table[pid] && has_kv[pid] && !has_name[pid] && !is_reserved_id(pid)) {
            print "MISSING_NAME:" pid
          }
        }
      }
    ' "$merged_file" 2>/dev/null || true)"

    local f_line=""
    local has_forced_login=0
    local forced_login_val=""
    local has_forced_workspace=0
    local has_model_instructions=0
    local payload=""
    local p_id=""
    local p_detail=""
    if [ -n "$findings" ]; then
      while IFS= read -r f_line; do
        case "$f_line" in
          RESERVED_BLOCK:*)
            p_id="${f_line#RESERVED_BLOCK:}"
            warn "检测到保留内置表段 [model_providers.${p_id}]（Codex CLI 0.177+ 禁止覆盖内置 provider ID '${p_id}'，启动会报错；建议改名或移除该段）。"
            ;;
          RESERVED_BAD_OVERRIDE:*)
            payload="${f_line#RESERVED_BAD_OVERRIDE:}"
            p_id="${payload%%:*}"
            p_detail="${payload#*:}"
            warn "检测到保留内置表段 [model_providers.${p_id}] 覆盖了非允许字段 (${p_detail})，Codex CLI 启动会报错（建议移除这些字段或改用自定义 provider ID）。"
            ;;
          CHAT_WIRE:*)
            warn "检测到其他 provider [model_providers.${f_line#CHAT_WIRE:}] 使用已废弃的 wire_api = \"chat\"，Codex CLI 启动可能会报错（建议改为 \"responses\" 或移除该段）。"
            ;;
          BAD_WIRE:*)
            payload="${f_line#BAD_WIRE:}"
            p_id="${payload%%:*}"
            p_detail="${payload#*:}"
            warn "检测到其他 provider [model_providers.${p_id}] 使用无效 wire_api = \"${p_detail}\"（仅支持 \"responses\"），Codex CLI 启动会报错。"
            ;;
          AWS_UNSUPPORTED:*)
            warn "检测到其他 provider [model_providers.${f_line#AWS_UNSUPPORTED:}] 配置了 aws 字段，Codex CLI 仅允许 amazon-bedrock / amazon-bedrock-runtime 使用 aws。"
            ;;
          EMPTY_AUTH_CMD:*)
            warn "检测到其他 provider [model_providers.${f_line#EMPTY_AUTH_CMD:}] 的 auth.command 为空或仅含空白，Codex CLI 启动会报错。"
            ;;
          AUTH_COMBO:*)
            payload="${f_line#AUTH_COMBO:}"
            p_id="${payload%%:*}"
            p_detail="${payload#*:}"
            warn "检测到其他 provider [model_providers.${p_id}] 同时配置了 auth 与 ${p_detail}，Codex CLI 禁止两者混用，启动会报错。"
            ;;
          MISSING_NAME:*)
            warn "检测到其他 provider [model_providers.${f_line#MISSING_NAME:}] 缺少必填字段 name，Codex CLI 启动可能会报错（建议补齐 name = \"...\"）。"
            ;;
          FORCED_LOGIN:*)
            has_forced_login=1
            forced_login_val="$(printf '%s' "${f_line#FORCED_LOGIN:}" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
            ;;
          FORCED_WORKSPACE:*)
            has_forced_workspace=1
            ;;
          MODEL_INSTRUCTIONS:*)
            has_model_instructions=1
            ;;
        esac
      done <<EOF
$findings
EOF
    fi

    if [ "$has_forced_login" = "1" ] && [ -f "${CODEX_DIR}/auth.json" ]; then
      local auth_mode=""
      auth_mode="$(detect_auth_json_mode "${CODEX_DIR}/auth.json")"
      if [ "$forced_login_val" = "chatgpt" ] && [ "$auth_mode" = "chatgpt" ]; then
        info "提示：顶层 forced_login_method = \"chatgpt\" 与当前 auth.json 登录方式一致（不会触发自动登出）。"
      elif [ "$forced_login_val" = "api" ] && [ "$auth_mode" = "api" ]; then
        info "提示：顶层 forced_login_method = \"api\" 与当前 auth.json 登录方式一致（不会触发自动登出）。"
      elif { [ "$forced_login_val" = "chatgpt" ] && [ "$auth_mode" = "api" ]; } || { [ "$forced_login_val" = "api" ] && [ "$auth_mode" = "chatgpt" ]; }; then
        warn "安全警告：顶层 forced_login_method = \"${forced_login_val}\" 与现有 auth.json（${auth_mode}）不匹配！codex exec 启动时会自动登出并删除 auth.json。"
      else
        warn "安全提示：检测到顶层 forced_login_method 与现有 auth.json 共存；若二者登录方式不匹配，codex exec 启动时会自动登出并删除 auth.json。"
      fi
    fi

    if [ "$has_forced_workspace" = "1" ] && [ -f "${CODEX_DIR}/auth.json" ]; then
      warn "安全提示：检测到顶层 forced_chatgpt_workspace_id 与现有 auth.json 共存；若当前凭据工作区 ID 不匹配，codex exec 启动时会自动登出并删除 auth.json。"
    fi

    if [ "$has_model_instructions" = "1" ]; then
      info "提示：检测到顶层 model_instructions_file；该文件会覆盖 APICloud 模型目录返回的默认 base_instructions。"
    fi

    local v2_profiles=""
    local pfile=""
    for pfile in "${CODEX_DIR}"/*.config.toml; do
      [ -f "$pfile" ] || continue
      if [ -z "$v2_profiles" ]; then
        v2_profiles="$(basename -- "$pfile")"
      else
        v2_profiles="${v2_profiles}, $(basename -- "$pfile")"
      fi
    done
    if [ -n "$v2_profiles" ]; then
      info "提示：检测到 Codex V2 profile 文件 (${v2_profiles})；使用 -p/--profile 时该文件会覆盖 APICloud 基础配置。"
    fi

    if [ -f "${CODEX_DIR}/auth.json" ]; then
      info "提示：保留了本地 ${CODEX_DIR}/auth.json（未修改）。APICloud 已设置 requires_openai_auth = false 会优先使用 APICloud 密钥，但 codex login status 仍会显示 auth.json 状态。"
    fi
    local env_hits=""
    [ -n "${OPENAI_API_KEY:-}" ] && env_hits="${env_hits} OPENAI_API_KEY"
    [ -n "${OPENAI_BASE_URL:-}" ] && env_hits="${env_hits} OPENAI_BASE_URL"
    [ -n "${CODEX_API_KEY:-}" ] && env_hits="${env_hits} CODEX_API_KEY"
    if [ -n "$env_hits" ]; then
      info "提示：检测到环境变量${env_hits}；当前 APICloud 配置会优先覆盖这些变量。"
    fi
  }

  # ---------------------------------------------------------------------------
  # apicloud-edge (macOS Apple Silicon local network accelerator) coordination
  # ---------------------------------------------------------------------------

  is_darwin_arm64() {
    local os_name=""
    local arch_name=""
    os_name="$(uname -s 2>/dev/null || true)"
    arch_name="$(uname -m 2>/dev/null || true)"
    [ "$os_name" = "Darwin" ] && [ "$arch_name" = "arm64" ]
  }

  find_apicloud_edge_bin() {
    local norm_home=""
    if [ -n "${HOME:-}" ] && [ -d "$HOME" ]; then
      norm_home="$(trim_trailing_slashes "$HOME")"
      local local_bin=""
      if [ "$norm_home" = "/" ]; then
        local_bin="/.local/bin/apicloud-edge"
      else
        local_bin="${norm_home}/.local/bin/apicloud-edge"
      fi
      if [ -x "$local_bin" ] && [ ! -d "$local_bin" ]; then
        printf '%s' "$local_bin"
        return 0
      fi
    fi
    local path_bin=""
    path_bin="$(command -v apicloud-edge 2>/dev/null || true)"
    if [ -n "$path_bin" ] && [ -x "$path_bin" ] && [ ! -d "$path_bin" ]; then
      printf '%s' "$path_bin"
      return 0
    fi
    return 1
  }

  edge_launchd_plist_path() {
    if [ -z "${HOME:-}" ] || [ ! -d "$HOME" ]; then
      return 1
    fi
    local norm_home=""
    norm_home="$(trim_trailing_slashes "$HOME")"
    if [ "$norm_home" = "/" ]; then
      printf '/Library/LaunchAgents/io.apicloud.edge.plist'
    else
      printf '%s/Library/LaunchAgents/io.apicloud.edge.plist' "$norm_home"
    fi
    return 0
  }

  is_loopback_http_url() {
    local raw="$1"
    local lc=""
    lc="$(printf '%s' "$raw" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
    case "$lc" in
      http://*)
        local rest="${lc#http://}"
        local authority="${rest%%/*}"
        authority="${authority%%\?*}"
        authority="${authority%%#*}"
        case "$authority" in
          *@*) return 1 ;;
        esac
        case "$authority" in
          127.0.0.1:[0-9]*|localhost:[0-9]*|\[::1\]:[0-9]*)
            local port="${authority##*:}"
            case "$port" in
              ''|*[!0-9]*) return 1 ;;
              *) return 0 ;;
            esac
            ;;
        esac
        return 1
        ;;
      *) return 1 ;;
    esac
  }

  extract_loopback_origin() {
    local raw="$1"
    if ! is_loopback_http_url "$raw"; then
      return 1
    fi
    local lc=""
    lc="$(printf '%s' "$raw" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
    local rest="${lc#http://}"
    local authority="${rest%%/*}"
    authority="${authority%%\?*}"
    authority="${authority%%#*}"
    printf 'http://%s' "$authority"
    return 0
  }

  # Inspect `$CONFIG_FILE` across ALL 5 TOML 1.0 provider styles (standard table, dotted key,
  # `[model_providers]` sub-key, inline `OpenAI = { ... }`, top-level `model_providers = { ... }`).
  # Outputs `active_openai|base_url|model_catalog_url|model_provider` (empty when file is missing/unreadable).
  # `active_openai` is 1 ONLY when BOTH `[model_providers.OpenAI]` exists AND top-level `model_provider == "OpenAI"`.
  inspect_existing_openai_provider() {
    if [ ! -f "$CONFIG_FILE" ] || [ -d "$CONFIG_FILE" ]; then
      return 0
    fi
    if has_nul_bytes "$CONFIG_FILE"; then
      return 0
    fi
    LC_ALL=C awk "${TOML_AWK_LIB}"'
      function scan_inline_oai_base(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl, bres) {
        sub(/^[ \t]+/, "", raw_tbl)
        if (substr(raw_tbl, 1, 1) != "{") return
        has_oai = 1
        n = length(raw_tbl)
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
        cur_seg = ""; done_tbl = 0
        for (i = 2; i <= n; i++) {
          ch = substr(raw_tbl, i, 1)
          if (idq) {
            if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
            if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
            if (substr(raw_tbl, i, 3) == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (isq) {
            if (substr(raw_tbl, i, 3) == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (idq1) {
            if (esc) { esc = 0 } else if (ch == BS) { esc = 1 } else if (ch == DQ) { idq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (isq1) {
            if (ch == SQ) { isq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (ch == "#") {
            while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
            cur_seg = cur_seg " "; continue
          }
          tri = substr(raw_tbl, i, 3)
          if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
          if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
          if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
          if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
          if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
          if (ch == "}") {
            if (cd == 0) { done_tbl = 1 } else { cd--; cur_seg = cur_seg ch; continue }
          }
          if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
            gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
            if (cur_seg != "") {
              delete ep
              ecnt = parse_key_path(cur_seg, ep)
              if (ecnt == 1 && ep[1] == "base_url") {
                vraw = substr(cur_seg, ep["eq_pos"])
                delete bres
                if (parse_toml_string_value(vraw, 1, bres)) cur_base = bres["val"]
              } else if (ecnt == 1 && ep[1] == "model_catalog_url") {
                vraw = substr(cur_seg, ep["eq_pos"])
                delete bres
                if (parse_toml_string_value(vraw, 1, bres)) cur_cat = bres["val"]
              }
            }
            cur_seg = ""
            if (done_tbl) break
            continue
          }
          if (ch == "\n" || ch == "\r") { cur_seg = cur_seg " " } else { cur_seg = cur_seg ch }
        }
      }
      function scan_inline_mp_base(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl, bres) {
        sub(/^[ \t]+/, "", raw_tbl)
        if (substr(raw_tbl, 1, 1) != "{") return
        n = length(raw_tbl)
        idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
        cur_seg = ""; done_tbl = 0
        for (i = 2; i <= n; i++) {
          ch = substr(raw_tbl, i, 1)
          if (idq) {
            if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
            if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
            if (substr(raw_tbl, i, 3) == TRI_DQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (isq) {
            if (substr(raw_tbl, i, 3) == TRI_SQ) {
              qrun = 0
              while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
              close_cnt = (qrun > 5) ? 5 : qrun
              isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
            }
            cur_seg = cur_seg ch; continue
          }
          if (idq1) {
            if (esc) { esc = 0 } else if (ch == BS) { esc = 1 } else if (ch == DQ) { idq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (isq1) {
            if (ch == SQ) { isq1 = 0 }
            cur_seg = cur_seg ch; continue
          }
          if (ch == "#") {
            while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
            cur_seg = cur_seg " "; continue
          }
          tri = substr(raw_tbl, i, 3)
          if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
          if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
          if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
          if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
          if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
          if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
          if (ch == "}") {
            if (cd == 0) { done_tbl = 1 } else { cd--; cur_seg = cur_seg ch; continue }
          }
          if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
            gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
            if (cur_seg != "") {
              delete ep
              ecnt = parse_key_path(cur_seg, ep)
              if (ecnt == 1 && ep[1] == "OpenAI") {
                vraw = substr(cur_seg, ep["eq_pos"])
                scan_inline_oai_base(vraw)
              } else if (ecnt == 2 && ep[1] == "OpenAI") {
                has_oai = 1
                if (ep[2] == "base_url") {
                  vraw = substr(cur_seg, ep["eq_pos"])
                  delete bres
                  if (parse_toml_string_value(vraw, 1, bres)) cur_base = bres["val"]
                } else if (ep[2] == "model_catalog_url") {
                  vraw = substr(cur_seg, ep["eq_pos"])
                  delete bres
                  if (parse_toml_string_value(vraw, 1, bres)) cur_cat = bres["val"]
                }
              }
            }
            cur_seg = ""
            if (done_tbl) break
            continue
          }
          if (ch == "\n" || ch == "\r") { cur_seg = cur_seg " " } else { cur_seg = cur_seg ch }
        }
      }
      BEGIN {
        init_toml()
        in_sec = 0; in_mp = 0; in_oai = 0; has_oai = 0
        in_inline_kind = ""; inline_buf = ""
        cur_provider = ""; cur_base = ""; cur_cat = ""
        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        if (in_inline_kind != "") {
          inline_buf = inline_buf "\n" line
          scan_toml_state(line, st)
          if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
            if (in_inline_kind == "mp") scan_inline_mp_base(inline_buf)
            else scan_inline_oai_base(inline_buf)
            in_inline_kind = ""; inline_buf = ""
          }
          next
        }
        in_ml = (st["in_dq"] || st["in_sq"])
        if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
          delete hparts
          hcnt = parse_table_header(line, hparts)
          if (hcnt > 0) {
            in_sec = 1
            in_mp = (!hparts["is_arr"] && hcnt == 1 && hparts[1] == "model_providers") ? 1 : 0
            in_oai = (!hparts["is_arr"] && hcnt == 2 && hparts[1] == "model_providers" && hparts[2] == "OpenAI") ? 1 : 0
            if (in_oai) has_oai = 1
            next
          }
          delete kparts
          kcnt = parse_key_path(line, kparts)
          if (kcnt > 0) {
            raw_v = substr(line, kparts["eq_pos"])
            if (!in_sec && kcnt == 1 && kparts[1] == "model_provider") {
              delete pres
              if (parse_toml_string_value(line, kparts["eq_pos"], pres)) cur_provider = pres["val"]
            } else if ((in_oai && kcnt == 1 && kparts[1] == "base_url") || (in_mp && kcnt == 2 && kparts[1] == "OpenAI" && kparts[2] == "base_url") || (!in_sec && kcnt == 3 && kparts[1] == "model_providers" && kparts[2] == "OpenAI" && kparts[3] == "base_url")) {
              has_oai = 1
              delete bres
              if (parse_toml_string_value(line, kparts["eq_pos"], bres)) cur_base = bres["val"]
            } else if ((in_oai && kcnt == 1 && kparts[1] == "model_catalog_url") || (in_mp && kcnt == 2 && kparts[1] == "OpenAI" && kparts[2] == "model_catalog_url") || (!in_sec && kcnt == 3 && kparts[1] == "model_providers" && kparts[2] == "OpenAI" && kparts[3] == "model_catalog_url")) {
              has_oai = 1
              delete bres
              if (parse_toml_string_value(line, kparts["eq_pos"], bres)) cur_cat = bres["val"]
            } else if ((in_mp && kcnt == 2 && kparts[1] == "OpenAI") || (!in_sec && kcnt == 3 && kparts[1] == "model_providers" && kparts[2] == "OpenAI")) {
              has_oai = 1
            } else if (!in_sec && kcnt == 1 && kparts[1] == "model_providers") {
              trim_v = raw_v
              sub(/^[ \t]+/, "", trim_v)
              if (substr(trim_v, 1, 1) == "{") {
                scan_toml_state(line, st)
                if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                  in_inline_kind = "mp"; inline_buf = trim_v
                } else {
                  scan_inline_mp_base(trim_v)
                }
                next
              }
            } else if ((in_mp && kcnt == 1 && kparts[1] == "OpenAI") || (!in_sec && kcnt == 2 && kparts[1] == "model_providers" && kparts[2] == "OpenAI")) {
              trim_v = raw_v
              sub(/^[ \t]+/, "", trim_v)
              if (substr(trim_v, 1, 1) == "{") {
                scan_toml_state(line, st)
                if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                  in_inline_kind = "oai"; inline_buf = trim_v
                } else {
                  scan_inline_oai_base(trim_v)
                }
                next
              }
            }
          }
        }
        scan_toml_state(line, st)
      }
      END {
        sub(/\/+$/, "", cur_base)
        sub(/\/+$/, "", cur_cat)
        active_oai = (has_oai && cur_provider == "OpenAI") ? 1 : 0
        if (!active_oai) { cur_base = ""; cur_cat = "" }
        printf "%d|%s|%s|%s\n", active_oai, cur_base, cur_cat, cur_provider
      }
    ' "$CONFIG_FILE" 2>/dev/null || true
  }

  detect_existing_openai_base_url() {
    local info_line=""
    info_line="$(inspect_existing_openai_provider || true)"
    [ -n "$info_line" ] || return 0
    local rest="${info_line#*|}"
    local base_val="${rest%%|*}"
    if [ -n "$base_val" ]; then
      printf '%s\n' "$base_val"
    fi
  }

  detect_existing_openai_catalog_url() {
    local info_line=""
    info_line="$(inspect_existing_openai_provider || true)"
    [ -n "$info_line" ] || return 0
    local rest="${info_line#*|}"
    rest="${rest#*|}"
    local cat_val="${rest%%|*}"
    if [ -n "$cat_val" ]; then
      printf '%s\n' "$cat_val"
    fi
  }

  has_active_openai_provider() {
    local info_line=""
    info_line="$(inspect_existing_openai_provider || true)"
    [ "${info_line%%|*}" = "1" ]
  }

  # Wait up to ~4s for restarted apicloud-edge daemon UDS to become ready after `launchctl kickstart -k`.
  # When `prev_pid` is given, prefer waiting until a new PID takes over so we do not inspect the old
  # process while it is still inside its 3s graceful drain window.
  wait_for_edge_status_fields() {
    local edge_bin="$1"
    local prev_pid="${2:-}"
    local attempts=0
    local fields=""
    local last_running=""
    while [ "$attempts" -lt 20 ]; do
      fields="$(query_edge_status_fields "$edge_bin" || true)"
      if [ -n "$fields" ] && [ "${fields%%|*}" = "1" ]; then
        local cur_pid="${fields##*|}"
        if [ -z "$prev_pid" ] || [ "$prev_pid" = "0" ] || [ -z "$cur_pid" ] || [ "$cur_pid" = "0" ] || [ "$cur_pid" != "$prev_pid" ]; then
          printf '%s\n' "$fields"
          return 0
        fi
        last_running="$fields"
      fi
      sleep 0.2 2>/dev/null || sleep 1
      attempts=$((attempts + 1))
    done
    if [ -n "$last_running" ]; then
      printf '%s\n' "$last_running"
      return 0
    fi
    return 1
  }

  # Invoke `apicloud-edge enable` with `/dev/tty` attached when launched from a pipe (`curl ... | bash`)
  # so interactive NO_PROXY & shell-proxy confirmation prompts remain usable.
  run_edge_enable() {
    local edge_bin="$1"
    local clean_origin="$2"
    if has_usable_tty && [ ! -t 0 ]; then
      "$edge_bin" enable --upstream "$clean_origin" < /dev/tty
    else
      "$edge_bin" enable --upstream "$clean_origin"
    fi
  }

  # Query `apicloud-edge status --json` (real `DaemonStatusPayload` schema) and output safe single-line pipe-delimited fields:
  # running|listen_addr|active_upstream|active_route_id|active_cf_pop|models_cache_hits|zstd_compressed_requests|zstd_saved_bytes|ws_prewarm_hits|pid
  query_edge_status_fields() {
    local edge_bin="$1"
    local raw_json=""
    raw_json="$("$edge_bin" status --json 2>/dev/null || true)"
    [ -n "$raw_json" ] || return 1
    if command -v python3 >/dev/null 2>&1; then
      printf '%s' "$raw_json" | python3 -c '
import json, re, sys
def clean(v):
    s = "" if v is None else str(v)
    return re.sub(r"[^A-Za-z0-9._:/\[\]+-]", "", s)[:128]
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(1)
if not isinstance(d, dict):
    sys.exit(1)
listen = clean(d.get("listen_addr", ""))
if "running" in d:
    running = "1" if d.get("running") is True else "0"
else:
    running = "1" if (listen and d.get("pid")) else "0"
routes = d.get("routes") if isinstance(d.get("routes"), list) else []
active_item = next((r for r in routes if isinstance(r, dict) and r.get("active") is True), None)
up_raw = d.get("active_upstream")
if not up_raw and active_item:
    up_raw = active_item.get("upstream")
if not up_raw and isinstance(d.get("upstreams"), list) and d["upstreams"]:
    up_raw = d["upstreams"][0]
upstream = clean(up_raw or "").rstrip("/")
route_raw = str(d.get("active_route_id") or (active_item.get("id") if active_item else "") or "")
if "|" in route_raw:
    route_raw = route_raw.split("|", 1)[1]
route = clean(route_raw)
pop_raw = d.get("active_cf_pop") or (active_item.get("cf_pop") if active_item else "")
pop = clean(pop_raw or "")
m = d.get("metrics") if isinstance(d.get("metrics"), dict) else {}
ch = str(int(m.get("models_cache_hits", 0)))
zr = str(int(m.get("zstd_compressed_requests", 0)))
raw_b = int(m.get("zstd_raw_bytes", 0))
comp_b = int(m.get("zstd_compressed_bytes", 0))
zs = str(int(d.get("zstd_saved_bytes", max(0, raw_b - comp_b))))
wh = str(int(m.get("ws_prewarm_hits", 0)))
pid = str(int(d.get("pid", 0) or 0))
print(f"{running}|{listen}|{upstream}|{route}|{pop}|{ch}|{zr}|{zs}|{wh}|{pid}")
' 2>/dev/null
      return $?
    fi
    printf '%s' "$raw_json" | LC_ALL=C awk '
      function grab_str(txt, key,    pat, s) {
        pat = "\"" key "\"[ \t]*:[ \t]*\"[^\"]*\""
        if (match(txt, pat)) {
          s = substr(txt, RSTART, RLENGTH)
          sub("^\\\"" key "\\\"[ \t]*:[ \t]*\\\"", "", s)
          sub(/"$/, "", s)
          gsub(/[^]A-Za-z0-9._:\/[+-]/, "", s)
          return substr(s, 1, 128)
        }
        return ""
      }
      function grab_route_suffix(txt, key,    pat, s, p) {
        pat = "\"" key "\"[ \t]*:[ \t]*\"[^\"]*\""
        if (match(txt, pat)) {
          s = substr(txt, RSTART, RLENGTH)
          sub("^\\\"" key "\\\"[ \t]*:[ \t]*\\\"", "", s)
          sub(/"$/, "", s)
          p = index(s, "|")
          if (p > 0) s = substr(s, p + 1)
          gsub(/[^]A-Za-z0-9._:\/[+-]/, "", s)
          return substr(s, 1, 128)
        }
        return ""
      }
      function grab_num(txt, key,    pat, s) {
        pat = "\"" key "\"[ \t]*:[ \t]*[0-9]+"
        if (match(txt, pat)) {
          s = substr(txt, RSTART, RLENGTH)
          sub("^\\\"" key "\\\"[ \t]*:[ \t]*", "", s)
          return s
        }
        return "0"
      }
      { buf = buf " " $0 }
      END {
        listen = grab_str(buf, "listen_addr")
        if (buf ~ /"running"[ \t]*:[ \t]*true/) run = "1"
        else if (buf ~ /"running"[ \t]*:[ \t]*false/) run = "0"
        else if (listen != "" && buf ~ /"pid"[ \t]*:[ \t]*[1-9][0-9]*/) run = "1"
        else run = "0"
        up = grab_str(buf, "active_upstream")
        if (up == "") up = grab_str(buf, "upstream")
        sub(/\/+$/, "", up)
        route = grab_route_suffix(buf, "active_route_id")
        pop = grab_str(buf, "active_cf_pop")
        if (pop == "") pop = grab_str(buf, "cf_pop")
        ch = grab_num(buf, "models_cache_hits")
        zr = grab_num(buf, "zstd_compressed_requests")
        zs = grab_num(buf, "zstd_saved_bytes")
        if (zs == "0") {
          rb = grab_num(buf, "zstd_raw_bytes") + 0
          cb = grab_num(buf, "zstd_compressed_bytes") + 0
          if (rb > cb) zs = sprintf("%.0f", rb - cb)
        }
        wh = grab_num(buf, "ws_prewarm_hits")
        pid = grab_num(buf, "pid")
        printf "%s|%s|%s|%s|%s|%s|%s|%s|%s|%s\n", run, listen, up, route, pop, ch, zr, zs, wh, pid
      }
    ' 2>/dev/null
  }

  disable_edge_launchd_if_present() {
    local plist=""
    plist="$(edge_launchd_plist_path 2>/dev/null || true)"
    if [ -z "$plist" ] || [ ! -e "$plist" ]; then
      return 1
    fi
    local edge_bin=""
    edge_bin="$(find_apicloud_edge_bin 2>/dev/null || true)"
    if [ -n "$edge_bin" ]; then
      "$edge_bin" disable --no-codex-edit >/dev/null 2>&1 || true
    fi
    if [ -e "$plist" ]; then
      if command -v launchctl >/dev/null 2>&1; then
        local uid=""
        uid="$(id -u 2>/dev/null || true)"
        if [ -n "$uid" ]; then
          launchctl bootout "gui/${uid}/io.apicloud.edge" >/dev/null 2>&1 || true
        fi
      fi
      rm -f -- "$plist" 2>/dev/null || true
    fi
    ok "已同步停用并卸载 apicloud-edge 后台守护进程 (io.apicloud.edge)。"
    return 0
  }

  # Download an edge release artifact safely:
  # - Production HTTPS: strictly enforces `--proto '=https' --proto-redir '=https' --max-redirs 3`
  # - Loopback HTTP (local tests only): permits http with `--noproxy '*'` and blocks non-loopback plain HTTP
  edge_curl_download() {
    local url="$1"
    local out_file="$2"
    local max_bytes="${3:-31457280}"
    EDGE_DL_HTTP_CODE="000"
    EDGE_DL_CONTENT_TYPE=""
    EDGE_DL_RC=0

    local curl_args=()
    case "$url" in
      https://*)
        curl_args=(-q -sSL --proto '=https' --proto-redir '=https' --max-redirs 3 --connect-timeout 10 --max-time 60 --max-filesize "$max_bytes" -o "$out_file" -w '%{http_code}|%{content_type}')
        if [ "${APICLOUD_NO_PROXY:-0}" = "1" ]; then
          curl_args=(-q --noproxy '*' -sSL --proto '=https' --proto-redir '=https' --max-redirs 3 --connect-timeout 10 --max-time 60 --max-filesize "$max_bytes" -o "$out_file" -w '%{http_code}|%{content_type}')
        fi
        ;;
      *)
        if is_loopback_http_url "$url"; then
          curl_args=(-q --noproxy '*' -sSL --proto '=http,https' --proto-redir '=http,https' --max-redirs 3 --connect-timeout 10 --max-time 60 --max-filesize "$max_bytes" -o "$out_file" -w '%{http_code}|%{content_type}')
        else
          err "安全策略拒绝通过非 HTTPS 地址下载二进制产物: ${url}"
          return 1
        fi
        ;;
    esac

    local meta=""
    meta="$(LC_ALL=C curl "${curl_args[@]}" -- "$url" 2>/dev/null)" || EDGE_DL_RC=$?
    EDGE_DL_HTTP_CODE="${meta%%|*}"
    EDGE_DL_CONTENT_TYPE="${meta#*|}"
    [ -z "$EDGE_DL_HTTP_CODE" ] && EDGE_DL_HTTP_CODE="000"
    if [ "$EDGE_DL_RC" -eq 0 ] && [ "$EDGE_DL_HTTP_CODE" = "200" ]; then
      return 0
    fi
    return 1
  }

  is_spa_html_fallback() {
    local ct="$1"
    local body_file="$2"
    if printf '%s' "$ct" | LC_ALL=C grep -qi 'text/html'; then
      return 0
    fi
    if [ -s "$body_file" ]; then
      local first_non_ws=""
      first_non_ws="$(LC_ALL=C tr -d ' \t\r\n' < "$body_file" 2>/dev/null | head -c 1 || true)"
      if [ "$first_non_ws" = "<" ]; then
        return 0
      fi
    fi
    return 1
  }

  # Parse manifest.json -> `version|asset|sha256|target` with strict regex validation (blocks path traversal).
  parse_edge_manifest_json() {
    local manifest_file="$1"
    [ -s "$manifest_file" ] || return 1
    if command -v python3 >/dev/null 2>&1; then
      python3 - "$manifest_file" <<'PY' 2>/dev/null
import json, re, sys
try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        d = json.load(f)
except Exception:
    sys.exit(1)
if not isinstance(d, dict):
    sys.exit(1)
ver = str(d.get("version", "")).strip()
asset = str(d.get("asset", "")).strip()
sha = str(d.get("sha256", "")).strip().lower()
target = str(d.get("target", "")).strip()
if not re.fullmatch(r"[0-9A-Za-z._+-]{1,32}", ver):
    sys.exit(1)
if not re.fullmatch(r"[A-Za-z0-9._-]+\.tar\.gz", asset) or ".." in asset:
    sys.exit(1)
if not re.fullmatch(r"[0-9a-f]{64}", sha):
    sys.exit(1)
if target and target != "aarch64-apple-darwin":
    sys.exit(1)
print(f"{ver}|{asset}|{sha}|{target}")
PY
      return $?
    fi
    LC_ALL=C awk '
      function grab(txt, key,    pat, s) {
        pat = "\"" key "\"[ \t]*:[ \t]*\"[^\"]*\""
        if (match(txt, pat)) {
          s = substr(txt, RSTART, RLENGTH)
          sub("^\\\"" key "\\\"[ \t]*:[ \t]*\\\"", "", s)
          sub(/"$/, "", s)
          return s
        }
        return ""
      }
      { buf = buf " " $0 }
      END {
        ver = grab(buf, "version")
        asset = grab(buf, "asset")
        sha = tolower(grab(buf, "sha256"))
        target = grab(buf, "target")
        if (!(ver ~ /^[0-9A-Za-z._+-]+$/) || length(ver) > 32) exit 1
        if (!(asset ~ /^[A-Za-z0-9._-]+\.tar\.gz$/) || index(asset, "..") > 0) exit 1
        if (!(sha ~ /^[0-9a-f]+$/) || length(sha) != 64) exit 1
        if (target != "" && target != "aarch64-apple-darwin") exit 1
        printf "%s|%s|%s|%s\n", ver, asset, sha, target
      }
    ' "$manifest_file" 2>/dev/null
  }

  install_or_upgrade_apicloud_edge() {
    if ! is_darwin_arm64; then
      warn "apicloud-edge 目前仅支持 macOS Apple Silicon (Darwin arm64)；当前平台 ($(uname -s 2>/dev/null || echo unknown)/$(uname -m 2>/dev/null || echo unknown)) 可直接使用默认直连配置。"
      return 0
    fi
    if ! command -v curl >/dev/null 2>&1 || ! command -v tar >/dev/null 2>&1 || ! command -v shasum >/dev/null 2>&1; then
      err "缺少安装依赖命令（需要 curl、tar、shasum）。"
      return 1
    fi
    if [ -z "${HOME:-}" ] || [ ! -d "$HOME" ]; then
      err "HOME 目录无效，无法安装 apicloud-edge。"
      return 1
    fi

    local clean_origin=""
    clean_origin="$(trim_trailing_slashes "$APICLOUD_ORIGIN")"
    local work_dir=""
    work_dir="$(mktemp -d -- "${TMPDIR:-/tmp}/apicloud-edge-dl.XXXXXX")" || { err "无法创建临时下载目录"; return 1; }
    chmod 700 "$work_dir" 2>/dev/null || true
    register_temp_rm_dir "$work_dir"

    local manifest_file="${work_dir}/manifest.json"
    local source_base="${clean_origin}/downloads"
    local fallback_base="${APICLOUD_EDGE_FALLBACK_BASE:-https://github.com/debug-zhang/apicloud/releases/latest/download}"
    fallback_base="$(trim_trailing_slashes "$fallback_base")"

    info "正在从 ${source_base}/manifest.json 获取 apicloud-edge 版本清单..."
    local need_fallback=0
    local fallback_reason=""
    if ! edge_curl_download "${source_base}/manifest.json" "$manifest_file" 65536; then
      if [ "$EDGE_DL_HTTP_CODE" = "404" ] && [ -n "$fallback_base" ]; then
        need_fallback=1
        fallback_reason="HTTP 404"
      else
        err "无法下载 apicloud-edge manifest.json (HTTP ${EDGE_DL_HTTP_CODE}, rc=${EDGE_DL_RC})。"
        return 1
      fi
    elif is_spa_html_fallback "$EDGE_DL_CONTENT_TYPE" "$manifest_file" && [ -n "$fallback_base" ]; then
      # APICloud SPA ServeDir fallback serves index.html (HTTP 200 text/html) when Nginx /downloads/ is not mounted
      need_fallback=1
      fallback_reason="SPA HTML fallback"
    fi

    if [ "$need_fallback" = "1" ]; then
      warn "网关镜像暂未托管 /downloads/manifest.json (${fallback_reason})，自动回退至 GitHub Release 下载源..."
      source_base="$fallback_base"
      if ! edge_curl_download "${source_base}/manifest.json" "$manifest_file" 65536; then
        err "无法下载 apicloud-edge manifest.json (HTTP ${EDGE_DL_HTTP_CODE}, rc=${EDGE_DL_RC})。"
        return 1
      fi
    fi

    local parsed=""
    if ! parsed="$(parse_edge_manifest_json "$manifest_file")" || [ -z "$parsed" ]; then
      err "manifest.json 格式非法或包含不安全字段，已中止安装。"
      return 1
    fi
    local m_ver="${parsed%%|*}"
    local m_rest="${parsed#*|}"
    local m_asset="${m_rest%%|*}"
    local m_rest2="${m_rest#*|}"
    local m_sha="${m_rest2%%|*}"

    local tar_file="${work_dir}/${m_asset}"
    info "正在下载 ${m_asset} (v${m_ver})..."
    if ! edge_curl_download "${source_base}/${m_asset}" "$tar_file" 31457280; then
      err "下载 ${m_asset} 失败 (HTTP ${EDGE_DL_HTTP_CODE}, rc=${EDGE_DL_RC})。"
      return 1
    fi

    local actual_sha=""
    actual_sha="$(shasum -a 256 -- "$tar_file" 2>/dev/null | LC_ALL=C awk '{print tolower($1)}')"
    if [ -z "$actual_sha" ] || [ "$actual_sha" != "$m_sha" ]; then
      err "SHA-256 校验失败！期望 ${m_sha}，实际 ${actual_sha:-empty}，已中止安装。"
      return 1
    fi
    ok "SHA-256 校验通过 (${actual_sha})。"

    local members=""
    members="$(tar -tzf "$tar_file" 2>/dev/null || true)"
    if [ "$members" != "apicloud-edge" ]; then
      err "压缩包成员校验失败（仅允许单文件 apicloud-edge），已中止安装。"
      return 1
    fi

    local extract_dir="${work_dir}/extract"
    mkdir -p -- "$extract_dir" || { err "无法创建解压目录"; return 1; }
    if ! tar -xzf "$tar_file" -C "$extract_dir" apicloud-edge; then
      err "解压 ${m_asset} 失败。"
      return 1
    fi
    if [ ! -f "${extract_dir}/apicloud-edge" ] || [ -L "${extract_dir}/apicloud-edge" ]; then
      err "解压产物不是普通文件，已中止安装。"
      return 1
    fi

    local norm_home=""
    norm_home="$(trim_trailing_slashes "$HOME")"
    local install_dir="${norm_home}/.local/bin"
    if [ "$norm_home" = "/" ]; then
      install_dir="/.local/bin"
    fi
    mkdir -p -- "$install_dir" || { err "无法创建安装目录: ${install_dir}"; return 1; }

    # Apple Silicon safe install: create a brand-new inode in the target directory, clear quarantine,
    # ensure valid code signature, and atomically rename into place (prevents arm64 vnode SIGKILL).
    local staging=""
    staging="$(mktemp -- "${install_dir}/.apicloud-edge.new.XXXXXX")" || { err "无法创建目标目录临时文件"; return 1; }
    register_temp_file "$staging"
    if ! cp -- "${extract_dir}/apicloud-edge" "$staging"; then
      err "复制新二进制失败。"
      return 1
    fi
    chmod 0755 "$staging" || { err "设置可执行权限失败"; return 1; }
    if command -v xattr >/dev/null 2>&1; then
      xattr -d com.apple.quarantine "$staging" 2>/dev/null || true
    fi
    if command -v codesign >/dev/null 2>&1; then
      if ! codesign --verify --strict "$staging" 2>/dev/null; then
        codesign -s - --force "$staging" >/dev/null 2>&1 || {
          err "macOS Apple Silicon 代码签名失败，已中止替换。"
          return 1
        }
      fi
    fi

    local target_bin="${install_dir}/apicloud-edge"
    if ! mv -f -- "$staging" "$target_bin"; then
      err "原子替换 ${target_bin} 失败。"
      return 1
    fi
    ok "已安装 apicloud-edge v${m_ver} 至 ${target_bin}。"

    # First-time or non-OpenAI onboarding: if `~/.codex/config.toml` has no active `model_provider = "OpenAI"`
    # section or lacks a valid non-placeholder key, guide model selection + API key + validation BEFORE `enable`.
    local existing_edge_key=""
    existing_edge_key="$(detect_existing_key 2>/dev/null || true)"
    if [ -n "$existing_edge_key" ]; then
      if ! existing_edge_key="$(printf '%s\n' "$existing_edge_key" | sanitize_api_key)"; then
        existing_edge_key=""
      fi
    fi
    if [ -n "$existing_edge_key" ] && is_placeholder_key "$existing_edge_key"; then
      existing_edge_key=""
    fi
    if ! has_active_openai_provider || [ -z "$existing_edge_key" ]; then
      info "检测到尚未激活 Codex APICloud 基础配置（model_provider = \"OpenAI\"），先为您完成基础配置再开启本地加速..."
      if ! confirm_transport_security; then
        return 1
      fi
      select_preset_model_by_choice "1"
      local bootstrap_model="$SELECTED_MODEL"
      if has_usable_tty; then
        print_model_preset_lines
        local m_pick=""
        if read_tty "请选择默认模型 [1-5, 默认 1]: " m_pick; then
          m_pick="$(trim_input "$m_pick")"
          if select_preset_model_by_choice "${m_pick:-1}"; then
            bootstrap_model="$SELECTED_MODEL"
          else
            warn "未识别选项 '${m_pick}'，使用默认模型 ${bootstrap_model}。"
          fi
        fi
      fi
      if ! prompt_api_key; then
        return 1
      fi
      if ! write_apicloud_config "$bootstrap_model" "$SELECTED_KEY"; then
        return 1
      fi
      validate_connection "$SELECTED_KEY"
      if has_usable_tty && [ -z "${APICLOUD_API_KEY:-}" ]; then
        local retry_edge_401=0
        while [ "${LAST_PROBE_STATUS:-000}" = "401" ] && [ "$retry_edge_401" -lt 2 ]; do
          local ans_edge_401=""
          if ! read_tty "API Key 认证失败 (401)，是否立即重新输入？[y/N]: " ans_edge_401; then
            break
          fi
          ans_edge_401="$(trim_input "$ans_edge_401")"
          case "$ans_edge_401" in
            y|Y|yes|YES)
              retry_edge_401=$((retry_edge_401 + 1))
              if ! prompt_api_key "1"; then
                return 1
              fi
              if ! write_apicloud_config "$bootstrap_model" "$SELECTED_KEY"; then
                return 1
              fi
              validate_connection "$SELECTED_KEY"
              ;;
            *)
              break
              ;;
          esac
        done
      fi
    fi

    local plist=""
    plist="$(edge_launchd_plist_path 2>/dev/null || true)"
    local uid=""
    uid="$(id -u 2>/dev/null || true)"
    if [ -n "$plist" ] && [ -f "$plist" ] && [ -n "$uid" ] && command -v launchctl >/dev/null 2>&1 && launchctl print "gui/${uid}/io.apicloud.edge" >/dev/null 2>&1; then
      info "检测到 io.apicloud.edge 已运行，正在热重启加载新版本..."
      local prev_pid=""
      local pre_st=""
      pre_st="$(query_edge_status_fields "$target_bin" || true)"
      if [ -n "$pre_st" ] && [ "${pre_st%%|*}" = "1" ]; then
        prev_pid="${pre_st##*|}"
      fi
      local need_reenable=0
      if launchctl kickstart -k "gui/${uid}/io.apicloud.edge" >/dev/null 2>&1; then
        # Poll briefly (up to 4s) until restarted daemon reports a new PID before comparing active upstream & URLs
        local cur_base=""
        cur_base="$(detect_existing_openai_base_url || true)"
        local cur_cat=""
        cur_cat="$(detect_existing_openai_catalog_url || true)"
        local post_st=""
        post_st="$(wait_for_edge_status_fields "$target_bin" "$prev_pid" || true)"
        local post_listen=""
        local post_up=""
        if [ -n "$post_st" ]; then
          local p_r1="${post_st#*|}"
          post_listen="${p_r1%%|*}"
          local p_r2="${p_r1#*|}"
          post_up="${p_r2%%|*}"
        fi
        local cur_port=""
        local post_port=""
        if [ -n "$cur_base" ]; then
          cur_port="$(extract_url_port "$cur_base")"
        fi
        if [ -n "$post_listen" ]; then
          post_port="$(extract_url_port "http://${post_listen}")"
        fi
        local expected_cat=""
        if [ -n "$post_listen" ]; then
          expected_cat="http://${post_listen}/backend-api/codex/models"
        fi
        if [ -z "$cur_base" ] || ! is_loopback_http_url "$cur_base" || [ "$post_up" != "$clean_origin" ] || { [ -n "$post_port" ] && [ "$cur_port" != "$post_port" ]; } || { [ -n "$expected_cat" ] && [ "$cur_cat" != "$expected_cat" ]; }; then
          need_reenable=1
        else
          ok "apicloud-edge 已无缝升级并重启完成。"
        fi
      else
        warn "launchctl kickstart 返回非零，尝试重新执行 enable..."
        need_reenable=1
      fi
      if [ "$need_reenable" = "1" ]; then
        info "同步更新 apicloud-edge 上游与 Codex 本地加速配置 (${clean_origin})..."
        run_edge_enable "$target_bin" "$clean_origin" || return 1
      fi
    else
      info "正在启用 apicloud-edge 并接入 ${clean_origin}..."
      run_edge_enable "$target_bin" "$clean_origin" || return 1
    fi
    return 0
  }

  manage_apicloud_edge_menu() {
    if ! is_darwin_arm64; then
      warn "apicloud-edge 本地网络加速目前仅支持 macOS Apple Silicon (Darwin arm64)。"
      info "当前系统为 $(uname -s 2>/dev/null || echo unknown)/$(uname -m 2>/dev/null || echo unknown)，请使用菜单 1-5 的直连配置与菜单 7 的延迟诊断。"
      return 0
    fi

    local edge_bin=""
    edge_bin="$(find_apicloud_edge_bin 2>/dev/null || true)"
    printf "\n%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "%b  APICloud 本地网络加速 (apicloud-edge · Apple Silicon)%b\n" "$C_BOLD" "$C_RESET"
    if [ -n "$edge_bin" ]; then
      printf "  %b已安装路径: %s%b\n" "$C_DIM" "$edge_bin" "$C_RESET"
    else
      printf "  %b当前状态: 尚未安装%b\n" "$C_DIM" "$C_RESET"
    fi
    printf "%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "  %b1)%b 安装 / 升级并启用本地加速\n" "$C_GREEN" "$C_RESET"
    printf "  %b2)%b 关闭本地加速并恢复直连\n" "$C_YELLOW" "$C_RESET"
    printf "  %b3)%b 查看加速状态与自检 (status / doctor)\n" "$C_BLUE" "$C_RESET"
    printf "  %bq)%b 退出\n\n" "$C_DIM" "$C_RESET"

    local sub_choice=""
    if ! read_tty "请选择操作 [1-3, 默认 1]: " sub_choice; then
      return 1
    fi
    sub_choice="$(trim_input "$sub_choice")"
    sub_choice="${sub_choice:-1}"

    case "$sub_choice" in
      1)
        install_or_upgrade_apicloud_edge
        return $?
        ;;
      2)
        if [ -n "$edge_bin" ]; then
          "$edge_bin" disable
          return $?
        fi
        if disable_edge_launchd_if_present; then
          info "请重新运行菜单 1-5 将 Codex 配置同步为直连公网地址。"
          return 0
        fi
        info "未检测到已安装的 apicloud-edge。"
        return 0
        ;;
      3)
        if [ -z "$edge_bin" ]; then
          warn "尚未安装 apicloud-edge，请先选择 1 安装并启用。"
          return 0
        fi
        "$edge_bin" status || true
        printf "\n"
        "$edge_bin" doctor || true
        return 0
        ;;
      q|Q|0)
        info "已取消。"
        return 0
        ;;
      *)
        warn "无效选项: ${sub_choice}"
        return 1
        ;;
    esac
  }

  EFFECTIVE_PROBE_BASE_URL=""
  EFFECTIVE_PROBE_ORIGIN=""
  EFFECTIVE_PROBE_FORCE_NOPROXY=0

  # Non-destructively merge APICloud top-level keys & [model_providers.OpenAI] section,
  # preserving all user-defined sections ([mcp_servers.*], [profiles.*], [projects.*], multiline strings, etc.).
  write_apicloud_config() {
    local model="$1"
    local api_key="$2"
    local clean_origin clean_base_url
    clean_origin="$(trim_trailing_slashes "$APICLOUD_ORIGIN")"
    clean_base_url="$(trim_trailing_slashes "$APICLOUD_BASE_URL")"

    local effective_base_url="$clean_base_url"
    local effective_catalog_origin="$clean_origin"
    local preserved_edge_origin=""
    local existing_base=""
    existing_base="$(detect_existing_openai_base_url || true)"
    if [ -n "$existing_base" ] && is_loopback_http_url "$existing_base"; then
      local existing_lb_origin=""
      existing_lb_origin="$(extract_loopback_origin "$existing_base" || true)"
      local edge_bin=""
      edge_bin="$(find_apicloud_edge_bin 2>/dev/null || true)"
      local edge_matched=0
      if [ -n "$edge_bin" ] && [ -n "$existing_lb_origin" ]; then
        local st_fields=""
        st_fields="$(query_edge_status_fields "$edge_bin" || true)"
        if [ -n "$st_fields" ]; then
          local st_running="${st_fields%%|*}"
          local st_r1="${st_fields#*|}"
          local st_listen="${st_r1%%|*}"
          local st_r2="${st_r1#*|}"
          local st_upstream="${st_r2%%|*}"
          local existing_lb_port=""
          existing_lb_port="$(extract_url_port "$existing_lb_origin")"
          local st_listen_port=""
          if [ -n "$st_listen" ]; then
            st_listen_port="$(extract_url_port "http://${st_listen}")"
          fi
          # Only preserve loopback acceleration when BOTH upstream AND listening port match apicloud-edge
          # (avoids silently hijacking configs pointing at another unrelated local proxy port).
          if [ "$st_running" = "1" ] && [ "$st_upstream" = "$clean_origin" ] && { [ -z "$st_listen_port" ] || [ "$existing_lb_port" = "$st_listen_port" ]; }; then
            if [ -n "$st_listen" ]; then
              preserved_edge_origin="http://${st_listen}"
            else
              preserved_edge_origin="$existing_lb_origin"
            fi
            effective_base_url="${preserved_edge_origin}/v1"
            effective_catalog_origin="$preserved_edge_origin"
            edge_matched=1
          fi
        fi
      fi
      if [ "$edge_matched" = "0" ]; then
        warn "检测到原配置指向本地回环加速地址 (${existing_base})，但 apicloud-edge 未运行或上游不匹配，已自动回退为直连公网地址 (${clean_base_url})。"
      fi
    fi

    EFFECTIVE_PROBE_BASE_URL="$effective_base_url"
    EFFECTIVE_PROBE_ORIGIN="$effective_catalog_origin"
    if [ -n "$preserved_edge_origin" ]; then
      EFFECTIVE_PROBE_FORCE_NOPROXY=1
    else
      EFFECTIVE_PROBE_FORCE_NOPROXY=0
    fi

    local escaped_key escaped_model escaped_origin escaped_catalog_origin escaped_base_url
    escaped_key="$(toml_escape "$api_key")"
    escaped_model="$(toml_escape "$model")"
    escaped_origin="$(toml_escape "$APICLOUD_ORIGIN")"
    escaped_catalog_origin="$(toml_escape "$effective_catalog_origin")"
    escaped_base_url="$(toml_escape "$effective_base_url")"

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")" || return 1
    validate_writable_target "$target_file" || return 1

    local target_dir
    target_dir="$(dirname -- "$target_file")"
    ensure_dir_secure "$target_dir" || return 1

    local tmp_top tmp_sec tmp_raw tmp_flags
    tmp_top="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-wtop.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_top"
    tmp_sec="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-wsec.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_sec"
    tmp_raw="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-wraw.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_raw"
    tmp_flags="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-wflags.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_flags"

    local strip_rc=0
    strip_apicloud_toml "$CONFIG_FILE" "$tmp_top" "$tmp_sec" "write" "$tmp_flags" || strip_rc=$?
    if [ "$strip_rc" -eq 3 ]; then
      err "现有配置文件 ${CONFIG_FILE} 包含非法 NUL 二进制字节，已中止以防损坏配置。"
      return 1
    elif [ "$strip_rc" -eq 4 ]; then
      err "现有配置文件 ${CONFIG_FILE} 使用了顶层 inline table 语法 model_providers = { ... }（TOML 1.0 禁止向其追加 [model_providers.OpenAI]）。请改为标准 [model_providers.<名称>] 表段后再运行本脚本（注意：小写 openai 为 Codex 内置保留 provider ID，请改名或移除），原文件未修改。"
      return 1
    elif [ "$strip_rc" -ne 0 ]; then
      err "现有配置文件 ${CONFIG_FILE} 存在未闭合的多行字符串或括号（TOML 语法损坏），已中止以防误删配置。"
      return 1
    fi

    backup_existing_config || return 1

    local final_tmp
    final_tmp="$(mktemp -- "${target_dir}/.config.toml.apicloud.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$final_tmp"

    {
      printf '# Managed by APICloud (%s)\n' "$escaped_origin"
      printf 'model_provider = "OpenAI"\n'
      printf 'model = "%s"\n' "$escaped_model"
      printf 'model_reasoning_effort = "high"\n'
      if [ -s "$tmp_top" ]; then
        cat "$tmp_top"
      fi
      printf '\n[model_providers.OpenAI]\n'
      printf 'base_url = "%s"\n' "$escaped_base_url"
      printf 'experimental_bearer_token = "%s"\n' "$escaped_key"
      printf 'model_catalog_url = "%s/backend-api/codex/models"\n' "$escaped_catalog_origin"
      printf 'name = "OpenAI"\n'
      printf 'requires_openai_auth = false\n'
      printf 'supports_standalone_web_search = true\n'
      printf 'supports_websockets = true\n'
      printf 'websocket_connect_timeout_ms = 5000\n'
      printf 'wire_api = "responses"\n'
      if [ -s "$tmp_sec" ]; then
        printf '\n'
        cat "$tmp_sec"
      fi
    } > "$tmp_raw" || { err "写入临时配置失败"; return 1; }

    normalize_blank_lines "$tmp_raw" "$final_tmp" || { err "规范化配置空行失败"; return 1; }

    if ! validate_toml_syntax "$final_tmp"; then
      err "生成的 TOML 语法校验未通过，已自动取消写入以保护原配置。"
      return 1
    fi

    if ! chmod -- 600 "$final_tmp" 2>/dev/null; then
      warn "设置临时文件权限 600 失败，请检查文件系统权限。"
    fi
    if ! mv -- "$final_tmp" "$target_file"; then
      err "原子替换配置文件失败: ${target_file}"
      return 1
    fi
    chmod -- 600 "$target_file" 2>/dev/null || true
    if [ -n "$preserved_edge_origin" ]; then
      ok "已无损合并写入 ${CONFIG_FILE} (model = ${model}，已保留 apicloud-edge 本地加速双地址 ${preserved_edge_origin}，其余配置段已完整保留)"
    else
      ok "已无损合并写入 ${CONFIG_FILE} (model = ${model}，其余配置段已完整保留)"
    fi
    if has_flag "$tmp_flags" "CATALOG"; then
      warn "检测到旧配置包含顶层 model_catalog_json（本地静态模型表），会覆盖 APICloud 实时目录导致新模型显示为 Custom，已自动移除（原配置已备份至 ${LAST_TS_BACKUP:-$BACKUP_FILE}）。"
    fi
    if has_flag "$tmp_flags" "PROFILE"; then
      warn "检测到旧配置包含顶层 profile（Codex CLI 0.177+ 已不再支持旧版顶层 profile），已自动移除（已保留全部 [profiles.*] 段，原配置备份至 ${LAST_TS_BACKUP:-$BACKUP_FILE}；新版请使用 -p <name> 与 <name>.config.toml）。"
    fi
    if has_flag "$tmp_flags" "RESERVED_OPENAI"; then
      warn "检测到非空保留内置表段 [model_providers.openai]（小写，Codex CLI 禁止覆盖内置 provider ID），已自动注释停用（原配置备份至 ${LAST_TS_BACKUP:-$BACKUP_FILE}）。"
    fi
    if [ -f "${CODEX_DIR}/models.json" ]; then
      info "提示：检测到本地旧文件 ${CODEX_DIR}/models.json，当前已启用 APICloud 实时目录，该文件已不再生效（保留未删除）。"
    fi
    warn_codex_conflicts "$target_file"
    return 0
  }

  # Validate model JSON payload strictly: returns 0 (non-empty list), 1 (empty list), 2 (invalid/error/wrong shape).
  validate_json_models_payload() {
    local body_file="$1"
    local require_models="${2:-0}"
    [ -s "$body_file" ] || return 2
    if command -v python3 >/dev/null 2>&1; then
      python3 - "$body_file" "$require_models" <<'PY' >/dev/null 2>&1
import json, sys
require_models = sys.argv[2] == "1"
try:
    with open(sys.argv[1], "r", encoding="utf-8") as f:
        data = json.load(f)
except Exception:
    sys.exit(2)
if not isinstance(data, dict):
    sys.exit(2)
if "error" in data:
    ev = data["error"]
    if not (ev is None or ev is False or ev in ("", {}, [])):
        sys.exit(2)
if require_models:
    items = data.get("models")
else:
    items = data.get("data") if isinstance(data.get("data"), list) else data.get("models")
if not isinstance(items, list):
    sys.exit(2)
sys.exit(0 if len(items) > 0 else 1)
PY
      return $?
    fi
    # Guard raw NUL bytes before BSD awk (which truncates at \x00)
    if has_nul_bytes "$body_file"; then
      return 2
    fi
    # Pure-POSIX BSD-awk RFC 8259 JSON scanner when python3 is absent (exact parity with Python branch)
    REQUIRE_MODELS="$require_models" LC_ALL=C awk '
      function is_ws(c) { return (c == " " || c == "\t" || c == "\r" || c == "\n") }
      function is_json_num(tok) { return (tok ~ /^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?$/) }
      function hex_val_j(s,    i, c, d, v) {
        if (length(s) != 4) return -1
        v = 0
        for (i = 1; i <= 4; i++) {
          c = substr(s, i, 1)
          if (c >= "0" && c <= "9") d = ord_j[c] - 48
          else if (c >= "A" && c <= "F") d = ord_j[c] - 55
          else if (c >= "a" && c <= "f") d = ord_j[c] - 87
          else return -1
          v = v * 16 + d
        }
        return v
      }
      function u8_j(cp) {
        if (cp < 1 || (cp >= 55296 && cp <= 57343)) return ""
        if (cp <= 127) return sprintf("%c", cp)
        if (cp <= 2047) return sprintf("%c%c", 192 + int(cp / 64), 128 + (cp % 64))
        return sprintf("%c%c%c", 224 + int(cp / 4096), 128 + (int(cp / 64) % 64), 128 + (cp % 64))
      }
      function finish_err() {
        if (!has_err) return 0
        if (err_kind == "obj" && err_empty == 1) return 0
        if (err_kind == "arr" && err_empty == 1) return 0
        if (err_kind == "str" && err_empty == 1) return 0
        if (err_kind == "null" || err_kind == "false") return 0
        return 1
      }
      function finalize_val(key, kind, empty_flag) {
        if (key == "error") {
          has_err = 1
          err_kind = kind
          err_empty = empty_flag
        } else if (key == "data") {
          has_data_arr = (kind == "arr") ? 1 : 0
          data_nonempty = (kind == "arr" && !empty_flag) ? 1 : 0
        } else if (key == "models") {
          has_models_arr = (kind == "arr") ? 1 : 0
          models_nonempty = (kind == "arr" && !empty_flag) ? 1 : 0
        }
      }
      function classify_prim(tok) {
        if (tok == "null") return "null"
        if (tok == "false") return "false"
        if (tok == "true") return "true"
        if (is_json_num(tok)) return "num"
        return "bad"
      }
      # Scan a JSON string starting right after the opening quote inside line[pos..n].
      # Sets str_out["end"] (index of closing quote), str_out["val"] (decoded if want_val), str_out["empty"].
      function scan_jstr(line, pos, want_val, out,    n, p, c, e, hx, cp, u) {
        n = length(line); p = pos
        out["val"] = ""; out["empty"] = 1
        while (p <= n) {
          c = substr(line, p, 1)
          if (ord_j[c] < 32) return 0
          if (c == DQ) { out["end"] = p; return 1 }
          if (c == BS) {
            if (p + 1 > n) return 0
            e = substr(line, p + 1, 1)
            out["empty"] = 0
            if (e == DQ || e == BS || e == "/" || e == "b" || e == "f" || e == "n" || e == "r" || e == "t") {
              if (want_val) {
                if (e == DQ) out["val"] = out["val"] DQ
                else if (e == BS) out["val"] = out["val"] BS
                else if (e == "/") out["val"] = out["val"] "/"
                else if (e == "b") out["val"] = out["val"] sprintf("%c", 8)
                else if (e == "f") out["val"] = out["val"] sprintf("%c", 12)
                else if (e == "n") out["val"] = out["val"] "\n"
                else if (e == "r") out["val"] = out["val"] sprintf("%c", 13)
                else if (e == "t") out["val"] = out["val"] "\t"
              }
              p += 2; continue
            }
            if (e == "u") {
              if (p + 5 > n) return 0
              hx = substr(line, p + 2, 4)
              cp = hex_val_j(hx)
              if (cp < 0) return 0
              if (want_val) {
                if (cp == 0) out["val"] = out["val"] sprintf("%c", 1) "NUL"
                else if (cp >= 55296 && cp <= 57343) out["val"] = out["val"] "?"
                else { u = u8_j(cp); out["val"] = out["val"] (u == "" ? "?" : u) }
              }
              p += 6; continue
            }
            return 0
          }
          out["empty"] = 0
          if (want_val) out["val"] = out["val"] c
          p++
        }
        # Unclosed string at EOL -> raw unescaped newline in JSON string (invalid RFC 8259)
        return 0
      }
      function push_c(kind) {
        cdepth++
        c_kind[cdepth] = kind
        c_state[cdepth] = (kind == "{") ? 1 : 10
        c_saw_comma[cdepth] = 0
        if (cdepth == 2) {
          top_val_kind = (kind == "{") ? "obj" : "arr"
          top_val_empty = 1
        } else if (cdepth > 2) {
          top_val_empty = 0
        }
      }
      function pop_c(close_ch) {
        if (cdepth <= 0) return 0
        if ((c_kind[cdepth] == "{" && close_ch != "}") || (c_kind[cdepth] == "[" && close_ch != "]")) return 0
        cdepth--
        if (cdepth == 1) {
          finalize_val(cur_key, top_val_kind, top_val_empty)
          c_state[1] = 8
        } else if (cdepth >= 2) {
          c_state[cdepth] = (c_kind[cdepth] == "{") ? 8 : 11
          top_val_empty = 0
        } else {
          root_done = 1
        }
        return 1
      }
      BEGIN {
        for (k = 1; k < 256; k++) ord_j[sprintf("%c", k)] = k
        DQ = sprintf("%c", 34); BS = sprintf("%c", 92)
        req_models = ENVIRON["REQUIRE_MODELS"]
        cdepth = 0; root_started = 0; root_done = 0; bad = 0
        cur_key = ""; top_val_kind = ""; top_val_empty = 1
        has_err = 0; err_kind = ""; err_empty = 1
        has_data_arr = 0; data_nonempty = 0; has_models_arr = 0; models_nonempty = 0
        # c_state for `{`: 1=expect_key_or_end, 3=expect_colon, 4=expect_val, 8=after_val
        # c_state for `[`: 10=expect_val_or_end, 11=after_val
      }
      {
        line = $0
        n = length(line)
        i = 1
        while (i <= n) {
          ch = substr(line, i, 1)
          if (is_ws(ch)) { i++; continue }
          if (!root_started) {
            if (ch != "{") { bad = 1; exit 2 }
            root_started = 1
            push_c("{")
            i++; continue
          }
          if (root_done) { bad = 1; exit 2 }
          cs = c_state[cdepth]
          if (cs == 1) {
            if (ch == "}") {
              if (c_saw_comma[cdepth]) { bad = 1; exit 2 }
              if (!pop_c("}")) { bad = 1; exit 2 }
              i++; continue
            }
            if (ch != DQ) { bad = 1; exit 2 }
            delete sout
            if (!scan_jstr(line, i + 1, (cdepth == 1), sout)) { bad = 1; exit 2 }
            if (cdepth == 1) cur_key = sout["val"]
            else top_val_empty = 0
            c_saw_comma[cdepth] = 0
            c_state[cdepth] = 3
            i = sout["end"] + 1; continue
          }
          if (cs == 3) {
            if (ch != ":") { bad = 1; exit 2 }
            c_state[cdepth] = 4
            i++; continue
          }
          if (cs == 4 || cs == 10) {
            if (cs == 10 && ch == "]") {
              if (c_saw_comma[cdepth]) { bad = 1; exit 2 }
              if (!pop_c("]")) { bad = 1; exit 2 }
              i++; continue
            }
            c_saw_comma[cdepth] = 0
            if (ch == DQ) {
              delete sout
              if (!scan_jstr(line, i + 1, 0, sout)) { bad = 1; exit 2 }
              if (cdepth == 1) finalize_val(cur_key, "str", sout["empty"])
              else top_val_empty = 0
              c_state[cdepth] = (cs == 4) ? 8 : 11
              i = sout["end"] + 1; continue
            }
            if (ch == "{" || ch == "[") {
              push_c(ch)
              i++; continue
            }
            p_start = i
            while (i <= n) {
              pc = substr(line, i, 1)
              if (pc == "," || pc == "}" || pc == "]" || is_ws(pc)) break
              i++
            }
            ptok = substr(line, p_start, i - p_start)
            pk = classify_prim(ptok)
            if (pk == "bad") { bad = 1; exit 2 }
            if (cdepth == 1) finalize_val(cur_key, pk, (pk == "null" || pk == "false") ? 1 : 0)
            else top_val_empty = 0
            c_state[cdepth] = (cs == 4) ? 8 : 11
            continue
          }
          if (cs == 8) {
            if (ch == ",") { c_saw_comma[cdepth] = 1; c_state[cdepth] = 1; i++; continue }
            if (ch == "}") {
              if (!pop_c("}")) { bad = 1; exit 2 }
              i++; continue
            }
            bad = 1; exit 2
          }
          if (cs == 11) {
            if (ch == ",") { c_saw_comma[cdepth] = 1; c_state[cdepth] = 10; i++; continue }
            if (ch == "]") {
              if (!pop_c("]")) { bad = 1; exit 2 }
              i++; continue
            }
            bad = 1; exit 2
          }
          bad = 1; exit 2
        }
      }
      END {
        if (bad || !root_started || !root_done || cdepth != 0) exit 2
        if (finish_err()) exit 2
        if (req_models == "1") {
          if (!has_models_arr) exit 2
          exit (models_nonempty ? 0 : 1)
        }
        if (has_data_arr) exit (data_nonempty ? 0 : 1)
        if (has_models_arr) exit (models_nonempty ? 0 : 1)
        exit 2
      }
    ' "$body_file"
  }

  transport_error_hint() {
    case "$1" in
      6) printf 'DNS 解析失败' ;;
      7) printf '无法连接服务器/连接被拒绝' ;;
      28) printf '连接或响应超时' ;;
      35) printf 'TLS/SSL 握手失败' ;;
      56) printf '接收响应中断' ;;
      60) printf 'TLS 证书校验失败' ;;
      63) printf '响应超过 5 MB 上限' ;;
    esac
  }

  # Fetch URL without curl --compressed so gzip bombs are bounded during decompression (<=5 MB disk/memory).
  bounded_fetch_models_body() {
    local url="$1"
    local escaped_header_key="$2"
    local out_body="$3"
    FETCH_RC=0
    FETCH_HTTP_CODE="000"
    FETCH_CONTENT_TYPE=""
    FETCH_OVER_LIMIT=0
    FETCH_GZIP_ERR=0

    local raw_body hdr_file
    raw_body="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-raw.XXXXXX")" || return 1
    register_temp_file "$raw_body"
    hdr_file="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-hdr.XXXXXX")" || return 1
    register_temp_file "$hdr_file"

    # `-q` MUST be the very first flag to ignore ~/.curlrc (prevents trace-ascii token leak / insecure overrides).
    local curl_args=(-q -sS -D "$hdr_file" -o "$raw_body" -w '%{http_code}|%{content_type}' --connect-timeout 6 --max-time 12 --max-filesize 5242880 --config -)
    if [ "${APICLOUD_NO_PROXY:-0}" = "1" ] || [ "${EFFECTIVE_PROBE_FORCE_NOPROXY:-0}" = "1" ]; then
      curl_args=(-q --noproxy '*' -sS -D "$hdr_file" -o "$raw_body" -w '%{http_code}|%{content_type}' --connect-timeout 6 --max-time 12 --max-filesize 5242880 --config -)
    fi

    local meta=""
    meta="$(printf 'header = "Authorization: Bearer %s"\nheader = "User-Agent: codex_cli_rs/0.180.0"\nheader = "originator: codex_cli_rs"\nheader = "Accept-Encoding: gzip"\n' "$escaped_header_key" \
      | curl "${curl_args[@]}" -- "$url" 2>/dev/null)" || FETCH_RC=$?

    FETCH_HTTP_CODE="${meta%%|*}"
    FETCH_CONTENT_TYPE="${meta#*|}"
    [ -z "$FETCH_HTTP_CODE" ] && FETCH_HTTP_CODE="000"

    if [ "$FETCH_RC" -eq 63 ]; then
      FETCH_OVER_LIMIT=1
      return 0
    fi
    if [ "$FETCH_HTTP_CODE" != "200" ]; then
      return 0
    fi

    local is_gzip=0
    if LC_ALL=C tr -d '\r' < "$hdr_file" 2>/dev/null | LC_ALL=C grep -qiE '^content-encoding:[[:space:]]*.*gzip'; then
      is_gzip=1
    fi

    if [ "$is_gzip" = "1" ]; then
      if ! command -v gzip >/dev/null 2>&1; then
        FETCH_GZIP_ERR=2
        return 0
      fi
      local gzip_rc=0
      gzip -dc -- "$raw_body" 2>/dev/null | head -c 5242881 > "$out_body"
      gzip_rc="${PIPESTATUS[0]:-0}"
      local out_size=""
      out_size="$(LC_ALL=C wc -c < "$out_body" 2>/dev/null | tr -d '[:space:]' || true)"
      case "$out_size" in
        ""|*[!0-9]*) out_size=5242881 ;;
      esac
      if [ "$out_size" -gt 5242880 ]; then
        FETCH_OVER_LIMIT=1
        return 0
      fi
      if [ "$gzip_rc" -ne 0 ]; then
        FETCH_GZIP_ERR=1
        return 0
      fi
    else
      local raw_size=""
      raw_size="$(LC_ALL=C wc -c < "$raw_body" 2>/dev/null | tr -d '[:space:]' || true)"
      case "$raw_size" in
        ""|*[!0-9]*) raw_size=5242881 ;;
      esac
      if [ "$raw_size" -gt 5242880 ]; then
        FETCH_OVER_LIMIT=1
        return 0
      fi
      cp -- "$raw_body" "$out_body" || return 1
    fi
    return 0
  }

  probe_codex_catalog() {
    local escaped_header_key="$1"
    local clean_origin="$2"
    local catalog_body
    catalog_body="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-catalog.XXXXXX")" || { warn "无法创建目录探测临时文件"; return 0; }
    register_temp_file "$catalog_body"

    if ! bounded_fetch_models_body "${clean_origin}/backend-api/codex/models" "$escaped_header_key" "$catalog_body"; then
      warn "无法创建目录探测临时文件。"
      return 0
    fi
    local cat_rc="$FETCH_RC"
    local cat_code="$FETCH_HTTP_CODE"
    local cat_ct="$FETCH_CONTENT_TYPE"

    if [ "$FETCH_OVER_LIMIT" = "1" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 响应超过 5 MB 上限（已中止下载或解压校验，请检查反向代理配置）。"
      return 0
    fi
    if [ "$FETCH_GZIP_ERR" = "2" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 返回 gzip 压缩响应，但当前环境缺少 gzip 命令，跳过 JSON 校验。"
      return 0
    fi
    if [ "$FETCH_GZIP_ERR" = "1" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 的 gzip 响应解压失败。"
      return 0
    fi
    if [ "$cat_code" = "200" ]; then
      if ! printf '%s' "$cat_ct" | grep -qi 'json'; then
        warn "实时模型目录 (/backend-api/codex/models) 返回非 JSON 响应（Content-Type: ${cat_ct:-unknown}，可能命中了前端 HTML/认证门户）。"
        return 0
      fi
      local cat_vrc=0
      validate_json_models_payload "$catalog_body" 1 || cat_vrc=$?
      if [ "$cat_vrc" -eq 0 ]; then
        ok "实时模型目录校验通过 (/backend-api/codex/models)。"
      elif [ "$cat_vrc" -eq 1 ]; then
        warn "实时模型目录 (/backend-api/codex/models) 返回空列表 []，请检查路由池 model_allowlist 或上游账号健康状态。"
      else
        warn "实时模型目录 (/backend-api/codex/models) 返回结构异常（Codex 期望 {\"models\":[...]} 清单，可能误返回了 /v1/models 或错误 JSON）。"
      fi
    elif [ "$cat_code" = "401" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 返回 HTTP 401：请检查反向代理是否正确转发了 Authorization 请求头。"
    elif [ "$cat_code" = "403" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 返回 HTTP 403：请检查反向代理或权限策略是否拦截了 /backend-api/codex/models。"
    elif [ "$cat_code" = "301" ] || [ "$cat_code" = "302" ] || [ "$cat_code" = "307" ] || [ "$cat_code" = "308" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 被重定向 (HTTP ${cat_code})，请检查网关反向代理配置。"
    elif [ "$cat_code" = "404" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 返回 HTTP 404：反向代理可能未转发该路径（Codex 将回退默认/空目录）。"
    elif [ "$cat_code" = "500" ] || [ "$cat_code" = "502" ] || [ "$cat_code" = "503" ] || [ "$cat_code" = "504" ]; then
      warn "实时模型目录 (/backend-api/codex/models) 返回 HTTP ${cat_code}：网关或上游服务暂不可用。"
    else
      local cat_hint=""
      cat_hint="$(transport_error_hint "$cat_rc")"
      if [ -n "$cat_hint" ]; then
        warn "实时模型目录 (/backend-api/codex/models) 检测返回 HTTP ${cat_code}（${cat_hint}）。"
      else
        warn "实时模型目录 (/backend-api/codex/models) 检测返回 HTTP ${cat_code}。"
      fi
    fi
    return 0
  }

  LAST_PROBE_STATUS="000"
  validate_connection() {
    local api_key="$1"
    LAST_PROBE_STATUS="000"
    if ! command -v curl >/dev/null 2>&1; then
      warn "未找到 curl，跳过在线连通性检测。"
      return 0
    fi
    local clean_base_url clean_origin
    clean_base_url="${EFFECTIVE_PROBE_BASE_URL:-$(trim_trailing_slashes "$APICLOUD_BASE_URL")}"
    clean_origin="${EFFECTIVE_PROBE_ORIGIN:-$(trim_trailing_slashes "$APICLOUD_ORIGIN")}"
    info "正在验证 ${clean_base_url}/models 连通性与 API Key 有效性..."
    local safe_key
    if ! safe_key="$(printf '%s\n' "$api_key" | sanitize_api_key)"; then
      warn "API Key 含异常字符，跳过在线探测。"
      return 0
    fi
    local escaped_header_key
    escaped_header_key="$(toml_escape "$safe_key")"

    local probe_body
    probe_body="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-probe.XXXXXX")" || { warn "无法创建探测临时文件"; return 0; }
    register_temp_file "$probe_body"

    if ! bounded_fetch_models_body "${clean_base_url}/models" "$escaped_header_key" "$probe_body"; then
      warn "无法创建探测临时文件，跳过在线探测。"
      return 0
    fi
    local curl_rc="$FETCH_RC"
    local http_code="$FETCH_HTTP_CODE"
    local content_type="$FETCH_CONTENT_TYPE"
    LAST_PROBE_STATUS="$http_code"

    if [ "$FETCH_OVER_LIMIT" = "1" ]; then
      warn "连通性检测响应超过 5 MB 上限（已中止下载或解压校验，请检查网关 URL 或代理配置；配置已保存）。"
      return 0
    fi
    if [ "$FETCH_GZIP_ERR" = "2" ]; then
      warn "网关返回 gzip 压缩响应，但当前环境缺少 gzip 命令，跳过 JSON 校验（配置已保存）。"
      return 0
    fi
    if [ "$FETCH_GZIP_ERR" = "1" ]; then
      warn "网关返回的 gzip 响应解压失败，请检查网关 URL 或代理配置（配置已保存）。"
      return 0
    fi

    if [ "$http_code" = "200" ]; then
      # Verify JSON Content-Type and model catalog payload so 200 HTML portal pages / error JSON / empty lists never false-pass (R2-155)
      if ! printf '%s' "$content_type" | grep -qi 'json'; then
        warn "网关返回 HTTP 200 但响应非预期模型 JSON（Content-Type: ${content_type:-unknown}），请检查网关 URL 或代理/认证门户。"
      else
        local vrc=0
        validate_json_models_payload "$probe_body" 0 || vrc=$?
        if [ "$vrc" -eq 0 ]; then
          ok "连通性校验通过 (HTTP 200 JSON)，现在可直接运行 codex 开始使用。"
          probe_codex_catalog "$escaped_header_key" "$clean_origin"
        elif [ "$vrc" -eq 1 ]; then
          warn "网关返回 HTTP 200 但模型列表为空 []，请检查路由池 model_allowlist 或上游账号健康状态（配置已保存）。"
        else
          warn "网关返回 HTTP 200 但响应非预期模型 JSON（可能含 error 字段或结构异常），请检查网关 URL 或代理/认证门户。"
        fi
      fi
    elif [ "$http_code" = "401" ]; then
      warn "认证校验返回 HTTP 401：API Key 无效或已吊销，请重新运行脚本并输入在 APICloud 新创建的 sk- 密钥。"
    elif [ "$http_code" = "403" ]; then
      warn "权限校验返回 HTTP 403：账号/团队状态异常或路由池无权限，请登录 Web 控制台检查。"
    elif [ "$http_code" = "404" ]; then
      warn "连通性检测返回 HTTP 404：请检查网关地址是否包含 /v1 或反向代理路由配置（配置已保存）。"
    elif [ "$http_code" = "429" ]; then
      warn "连通性校验触发限流 (HTTP 429)：请稍后重试，配置已保存。"
    elif [ "$http_code" = "500" ]; then
      warn "连通性检测返回 HTTP 500：网关内部错误，请稍后重试或检查服务端日志（配置已保存）。"
    elif [ "$http_code" = "502" ] || [ "$http_code" = "503" ] || [ "$http_code" = "504" ]; then
      warn "连通性检测返回 HTTP ${http_code}：网关或上游服务暂不可用，请稍后重试（配置已保存）。"
    elif [ "$http_code" = "301" ] || [ "$http_code" = "302" ] || [ "$http_code" = "307" ] || [ "$http_code" = "308" ]; then
      warn "连通性检测被重定向 (HTTP ${http_code})：请确认网关地址是否为最终 HTTPS 入口（配置已保存）。"
    else
      local transport_hint=""
      transport_hint="$(transport_error_hint "$curl_rc")"
      if [ -n "$transport_hint" ]; then
        warn "连通性检测返回 HTTP ${http_code}（${transport_hint}；配置已保存，若需绕过系统代理可设置 APICLOUD_NO_PROXY=1 重试）。"
      else
        warn "连通性检测返回 HTTP ${http_code}（配置已保存；若需绕过系统代理可设置 APICLOUD_NO_PROXY=1 重试）。"
      fi
    fi
    return 0
  }

  # Reverse non-destructive merge: removes only APICloud-managed top-level keys & [model_providers.OpenAI],
  # preserving any MCP servers, profiles, or project settings added before OR after initial setup.
  restore_default_config() {
    local edge_unloaded=0
    if disable_edge_launchd_if_present; then
      edge_unloaded=1
    fi

    if [ ! -e "$CONFIG_FILE" ] && [ ! -L "$CONFIG_FILE" ]; then
      if [ "$edge_unloaded" = "0" ]; then
        info "当前无 ${CONFIG_FILE}，已是默认配置。"
      fi
      return 0
    fi

    local target_file
    target_file="$(resolve_config_target "$CONFIG_FILE")" || return 1
    if [ -L "$CONFIG_FILE" ] && [ ! -e "$target_file" ]; then
      err "检测到悬空符号链接 ${CONFIG_FILE} -> ${target_file}（目标不存在），未创建空文件。"
      return 1
    fi
    validate_writable_target "$target_file" || return 1

    local target_dir
    target_dir="$(dirname -- "$target_file")"
    local tmp_top tmp_sec tmp_raw tmp_flags
    tmp_top="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-rtop.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_top"
    tmp_sec="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-rsec.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_sec"
    tmp_raw="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-rraw.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_raw"
    tmp_flags="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-rflags.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_flags"

    local strip_rc=0
    strip_apicloud_toml "$CONFIG_FILE" "$tmp_top" "$tmp_sec" "restore" "$tmp_flags" || strip_rc=$?
    if [ "$strip_rc" -eq 3 ]; then
      err "现有配置文件 ${CONFIG_FILE} 包含非法 NUL 二进制字节，未修改原文件。"
      return 1
    elif [ "$strip_rc" -ne 0 ]; then
      err "现有配置文件 ${CONFIG_FILE} 存在未闭合的多行字符串或括号（TOML 语法损坏），未修改原文件。"
      return 1
    fi

    # True no-op when no APICloud trace exists: do NOT back up or rewrite unrelated config.toml
    if ! has_flag "$tmp_flags" "APICLOUD_TRACE"; then
      info "未检测到 APICloud 相关配置，已跳过（未创建备份或修改 ${CONFIG_FILE}）。"
      return 0
    fi

    local tmp_preview
    tmp_preview="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-rpreview.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$tmp_preview"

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

    normalize_blank_lines "$tmp_raw" "$tmp_preview" || { err "规范化恢复配置失败"; return 1; }

    local is_empty_after=0
    if [ -z "$(tr -d '[:space:]' < "$tmp_preview")" ]; then
      is_empty_after=1
    else
      if ! validate_toml_syntax "$tmp_preview"; then
        err "移除 APICloud 配置后 TOML 校验未通过，未修改原文件（未创建新备份）。"
        return 1
      fi
    fi

    backup_existing_config || return 1

    # When no user content remains: preserve dotfiles symlink by truncating target_file instead of unlinking symlink (R2-084)
    if [ "$is_empty_after" = "1" ]; then
      if [ -L "$CONFIG_FILE" ]; then
        if ! : > "$target_file"; then
          err "清空符号链接目标文件失败: ${target_file}"
          return 1
        fi
        chmod -- 600 "$target_file" 2>/dev/null || true
      else
        if ! rm -f -- "$target_file"; then
          err "移除空配置文件失败: ${target_file}"
          return 1
        fi
      fi
      ok "已移除 APICloud 配置，恢复 Codex 默认设置（备份保留于 ${LAST_TS_BACKUP}）。"
      if [ -f "$BACKUP_FILE" ] && [ ! -L "$BACKUP_FILE" ]; then
        info "首次备份位于 ${BACKUP_FILE}（如需还原此前官方/第三方配置，请对比恢复；注意备份文件权限为 0600，可能包含历史 API Key，不再需要时可手动删除）。"
      fi
      return 0
    fi

    local final_tmp
    final_tmp="$(mktemp -- "${target_dir}/.config.toml.restore.XXXXXX")" || { err "无法创建临时文件"; return 1; }
    register_temp_file "$final_tmp"
    if ! cp -- "$tmp_preview" "$final_tmp"; then
      err "复制恢复临时文件失败: ${final_tmp}"
      return 1
    fi

    chmod -- 600 "$final_tmp" 2>/dev/null || true
    if ! mv -- "$final_tmp" "$target_file"; then
      err "原子写回恢复配置失败: ${target_file}"
      return 1
    fi
    chmod -- 600 "$target_file" 2>/dev/null || true
    ok "已移除 APICloud 配置并完整保留其余用户配置段（MCP / profiles / projects 等）。"
    if [ -f "$BACKUP_FILE" ] && [ ! -L "$BACKUP_FILE" ]; then
      info "首次备份位于 ${BACKUP_FILE}（如需找回安装前的 model / model_provider / model_reasoning_effort 等设置，可对比该文件；注意 0600 备份可能包含历史 API Key）。"
    elif [ -n "$LAST_TS_BACKUP" ]; then
      info "本次修改前备份位于 ${LAST_TS_BACKUP}（权限 0600，可能包含历史 API Key，不再需要时可手动删除）。"
    fi
  }

  detect_current_apicloud_model() {
    if [ ! -f "$CONFIG_FILE" ] || [ -d "$CONFIG_FILE" ]; then
      return 0
    fi
    if has_nul_bytes "$CONFIG_FILE"; then
      return 0
    fi
    LC_ALL=C awk "${TOML_AWK_LIB}"'
      BEGIN {
        init_toml()
        in_sec = 0; managed = 0; cur_provider = ""; cur_model = ""
        st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
      }
      {
        line = $0
        if (NR == 1) sub(/^\357\273\277/, "", line)
        sub(/\r$/, "", line)
        in_ml = (st["in_dq"] || st["in_sq"])
        if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
          delete hparts
          if (parse_table_header(line, hparts) > 0) {
            in_sec = 1
          } else if (!in_sec) {
            if (is_managed_comment(line)) managed = 1
            delete kparts
            kcnt = parse_key_path(line, kparts)
            if (kcnt == 1 && kparts[1] == "model_provider") {
              delete pres
              if (parse_toml_string_value(line, kparts["eq_pos"], pres)) cur_provider = pres["val"]
              else cur_provider = ""
            } else if (kcnt == 1 && kparts[1] == "model") {
              delete mres
              if (parse_toml_string_value(line, kparts["eq_pos"], mres)) cur_model = mres["val"]
            }
          }
        }
        scan_toml_state(line, st)
      }
      END {
        if (managed && cur_provider == "OpenAI" && cur_model != "") print cur_model
      }
    ' "$CONFIG_FILE" 2>/dev/null || true
  }

  extract_url_host() {
    local u="$1"
    u="${u#*://}"
    u="${u%%/*}"
    u="${u%%\?*}"
    u="${u%%#*}"
    u="${u##*@}"
    case "$u" in
      \[*\]:*) u="${u%%]*}]"; ;;
      \[*\]) ;;
      *:*) u="${u%%:*}" ;;
    esac
    printf '%s' "$u" | LC_ALL=C tr '[:upper:]' '[:lower:]'
  }

  extract_url_port() {
    local u="$1"
    local scheme="http"
    case "$u" in
      https://*|HTTPS://*) scheme="https" ;;
      http://*|HTTP://*) scheme="http" ;;
    esac
    u="${u#*://}"
    u="${u%%/*}"
    u="${u%%\?*}"
    u="${u%%#*}"
    u="${u##*@}"
    local port=""
    case "$u" in
      \[*\]:*) port="${u##*]:}" ;;
      \[*\]) port="" ;;
      *:*) port="${u##*:}" ;;
    esac
    case "$port" in
      ''|*[!0-9]*)
        if [ "$scheme" = "https" ]; then
          printf '443'
        else
          printf '80'
        fi
        ;;
      *)
        printf '%s' "$port"
        ;;
    esac
  }

  host_matches_no_proxy() {
    local host="$1"
    local port="${2:-}"
    local np=""
    # Match curl's precedence: lowercase `no_proxy` (even when set to empty) overrides `NO_PROXY`
    if [ "${no_proxy+x}" = "x" ]; then
      np="$no_proxy"
    else
      np="${NO_PROXY:-}"
    fi
    [ -z "$np" ] && return 1
    [ -z "$host" ] && return 1
    LC_ALL=C awk -v h="$host" -v tport="$port" -v np="$np" '
      BEGIN {
        sub(/^\[/, "", h)
        sub(/\]$/, "", h)
        is_ip = (h ~ /^[0-9.]+$/ || index(h, ":") > 0) ? 1 : 0
        n = split(np, items, ",")
        for (i = 1; i <= n; i++) {
          item = items[i]
          gsub(/^[ \t]+|[ \t]+$/, "", item)
          if (item == "") continue
          if (item == "*") { exit 0 }
          item_port = ""
          if (substr(item, 1, 1) == "[") {
            sub(/^\[/, "", item)
            if (match(item, /\]:[0-9]+$/)) {
              item_port = substr(item, RSTART + 2)
              item = substr(item, 1, RSTART - 1)
            } else {
              sub(/\]$/, "", item)
            }
          } else if (!(item ~ /:.*:/) && match(item, /:[0-9]+$/)) {
            item_port = substr(item, RSTART + 1)
            item = substr(item, 1, RSTART - 1)
          }
          if (item_port != "" && tport != "" && item_port != tport) continue
          item = tolower(item)
          sub(/^\./, "", item)
          if (item == "") continue
          if (h == item) { exit 0 }
          if (!is_ip && length(h) > length(item) && substr(h, length(h) - length(item)) == "." item) { exit 0 }
        }
        exit 1
      }
    '
  }

  is_europe_cf_pop() {
    case "$1" in
      AMS|FRA|LHR|CDG|WAW|ARN|MAD|MXP|ZRH|VIE|DUB|BRU|CPH|PRG|MAN|MRS|HAM|DUS|MUC|TXL|HEL|OSL|LIS|BCN|FCO|BUD|OTP|SOF|ATH|LUX)
        return 0
        ;;
      *)
        return 1
        ;;
    esac
  }

  probe_health_route() {
    local label="$1"
    local url="$2"
    local force_noproxy="$3"
    local hdr_file
    hdr_file="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-diag-hdr.XXXXXX")" || return 1
    register_temp_file "$hdr_file"

    local curl_args=(-q -sS -D "$hdr_file" -o /dev/null -w '%{http_code}|%{time_starttransfer}|%{http_version}' --connect-timeout 5 --max-time 8)
    if [ "$force_noproxy" = "1" ]; then
      curl_args=(-q --noproxy '*' -sS -D "$hdr_file" -o /dev/null -w '%{http_code}|%{time_starttransfer}|%{http_version}' --connect-timeout 5 --max-time 8)
    fi

    local meta=""
    local rc=0
    meta="$(LC_ALL=C curl "${curl_args[@]}" -- "$url" 2>/dev/null)" || rc=$?
    local code="${meta%%|*}"
    local rest="${meta#*|}"
    local ttfb_s="${rest%%|*}"
    local http_ver="${rest#*|}"
    [ -z "$code" ] && code="000"

    local ttfb_ms="N/A"
    if [ -n "$ttfb_s" ]; then
      ttfb_ms="$(LC_ALL=C awk -v t="$ttfb_s" 'BEGIN { if (t ~ /^[0-9]+(\.[0-9]+)?$/) printf "%.0fms", t * 1000; else print "N/A" }')"
    fi

    # Read CF-Ray from the FINAL response header block (skips proxy CONNECT / redirect headers)
    local cf_pop=""
    cf_pop="$(LC_ALL=C tr -d '\r' < "$hdr_file" 2>/dev/null | LC_ALL=C awk '
      {
        low = tolower($0)
        if (index(low, "http/") == 1) {
          cur_pop = ""
        } else if (index(low, "cf-ray:") == 1) {
          val = substr($0, 8)
          gsub(/^[ \t]+|[ \t]+$/, "", val)
          n = split(val, parts, "-")
          if (n >= 2) {
            pop = toupper(parts[n])
            if (pop ~ /^[A-Z0-9]+$/ && length(pop) >= 2 && length(pop) <= 8) cur_pop = pop
          }
        }
      }
      END {
        if (cur_pop != "") print cur_pop
      }
    ' || true)"

    if [ "$code" = "200" ]; then
      local extra=""
      if [ -n "$cf_pop" ]; then
        extra=" · CF PoP: ${cf_pop}"
      fi
      if [ -n "$http_ver" ] && [ "$http_ver" != "$meta" ] && [ "$http_ver" != "0" ]; then
        extra="${extra} · HTTP/${http_ver}"
      fi
      ok "${label}: HTTP 200 · 首包耗时 ${ttfb_ms}${extra}"
      if [ -n "$cf_pop" ] && is_europe_cf_pop "$cf_pop"; then
        warn "  检测到 Cloudflare 绕道欧洲节点 (${cf_pop})，建议开启亚洲出口代理（如东京/新加坡/香港）以大幅降低延迟。"
      fi
    else
      local hint=""
      hint="$(transport_error_hint "$rc")"
      if [ -n "$hint" ]; then
        warn "${label}: HTTP ${code} (${hint})"
      else
        warn "${label}: HTTP ${code}"
      fi
    fi
    return 0
  }

  probe_ws_route() {
    local label="$1"
    local url="$2"
    local force_noproxy="$3"

    local ws_body
    ws_body="$(mktemp -- "${TMPDIR:-/tmp}/apicloud-ws-body.XXXXXX")" || return 1
    register_temp_file "$ws_body"

    local ws_curl_args=(-q --http1.1 -v -sS -o "$ws_body" --connect-timeout 5 --max-time 8 --max-filesize 65536 -H 'User-Agent: codex_cli_rs/0.180.0' -H 'originator: codex_cli_rs' -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==')
    if [ "$force_noproxy" = "1" ]; then
      ws_curl_args=(-q --noproxy '*' --http1.1 -v -sS -o "$ws_body" --connect-timeout 5 --max-time 8 --max-filesize 65536 -H 'User-Agent: codex_cli_rs/0.180.0' -H 'originator: codex_cli_rs' -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==')
    fi

    # Stream unbuffered curl -v stderr (no auth secrets are sent on this probe) through a private
    # 0600 FIFO into a native Bash line-by-line loop (avoiding Debian/Ubuntu mawk 4 KiB pipe block
    # buffering) so an HTTP 101 Switching Protocols response exits immediately (~10ms) and kills
    # the idle upgraded curl process instead of blocking for --max-time.
    local ws_dir ws_fifo
    ws_dir="$(mktemp -d -- "${TMPDIR:-/tmp}/apicloud-ws-diag.XXXXXX")" || return 1
    chmod 700 "$ws_dir" 2>/dev/null || true
    register_temp_dir "$ws_dir"
    ws_fifo="${ws_dir}/pipe"
    if ! mkfifo -m 600 "$ws_fifo"; then
      return 1
    fi
    register_temp_file "$ws_fifo"

    local ws_code="000"
    local ws_early=0
    local ws_saw_get=0
    local ws_proxy_err_code=""
    local ws_rc=0
    local ws_cr ws_line ws_cand ws_tail
    ws_cr="$(printf '\r')"
    LC_ALL=C curl "${ws_curl_args[@]}" -- "$url" > /dev/null 2> "$ws_fifo" &
    local curl_pid=$!
    ACTIVE_BG_PID="$curl_pid"
    while IFS= read -r ws_line || [ -n "$ws_line" ]; do
      ws_line="${ws_line%"$ws_cr"}"
      case "$ws_line" in
        '> GET '*|'> get '*)
          ws_saw_get=1
          ;;
        '< HTTP/'*|'< http/'*)
          ws_cand=""
          IFS=' ' read -r _ _ ws_cand _ <<< "$ws_line"
          case "$ws_cand" in
            [0-9][0-9][0-9])
              if [ "$ws_saw_get" = "1" ]; then
                ws_code="$ws_cand"
                if [ "$ws_code" = "101" ]; then
                  ws_early=1
                  break
                fi
              else
                # Ignore any proxy CONNECT 2xx banner regardless of reason phrase; record proxy error status
                case "$ws_cand" in
                  2[0-9][0-9]) ;;
                  *) ws_proxy_err_code="$ws_cand" ;;
                esac
              fi
              ;;
          esac
          ;;
        *'CONNECT tunnel failed, response '[0-9][0-9][0-9]*|*'connect tunnel failed, response '[0-9][0-9][0-9]*)
          ws_tail="${ws_line#*response }"
          ws_cand="${ws_tail%%[^0-9]*}"
          case "$ws_cand" in
            [0-9][0-9][0-9])
              if [ -z "$ws_proxy_err_code" ]; then
                ws_proxy_err_code="$ws_cand"
              fi
              ;;
          esac
          ;;
      esac
    done < "$ws_fifo"

    if [ "$ws_early" = "1" ] || [ "$ws_code" = "101" ]; then
      kill "$curl_pid" 2>/dev/null || true
    fi
    wait "$curl_pid" 2>/dev/null || ws_rc=$?
    ACTIVE_BG_PID=""
    rm -f -- "$ws_fifo" 2>/dev/null || true
    rmdir -- "$ws_dir" 2>/dev/null || true
    if [ "$ws_code" = "000" ] && [ -n "$ws_proxy_err_code" ]; then
      ws_code="$ws_proxy_err_code"
    fi

    local ws_gw_code=""
    if [ "$ws_code" = "403" ] && [ -s "$ws_body" ]; then
      ws_gw_code="$(LC_ALL=C dd if="$ws_body" bs=4096 count=1 2>/dev/null | LC_ALL=C awk '
        { body = body $0 }
        END {
          if (body ~ /"error"[ \t]*:[ \t]*\{/) {
            err_obj = body
            sub(/^.*"error"[ \t]*:[ \t]*\{/, "", err_obj)
            if (match(err_obj, /"code"[ \t]*:[ \t]*"[A-Z][A-Z0-9_]+"/)) {
              seg = substr(err_obj, RSTART, RLENGTH)
              sub(/^"code"[ \t]*:[ \t]*"/, "", seg)
              sub(/"$/, "", seg)
              if (seg ~ /^[A-Z][A-Z0-9_]+$/ && length(seg) <= 64) print seg
            }
          }
        }
      ' || true)"
    fi
    rm -f -- "$ws_body" 2>/dev/null || true

    if [ "$ws_code" = "401" ] || [ "$ws_code" = "101" ] || [ "$ws_code" = "426" ]; then
      ok "${label}: WebSocket 握手路径可达 (${url} -> HTTP ${ws_code}，网关 WS 路由畅通)。"
    elif [ "$ws_code" = "403" ]; then
      if [ -n "$ws_gw_code" ]; then
        warn "${label}: WebSocket 探测收到网关策略拒绝 (HTTP 403, code=${ws_gw_code})；WS 路由本身已送达网关，请检查客户端版本/IP 白名单或路由池权限。"
      else
        warn "${label}: WebSocket 握手探测返回 HTTP 403（非网关响应）：可能被企业代理或 WAF 阻断 WebSocket Upgrade。"
      fi
    else
      local ws_hint=""
      ws_hint="$(transport_error_hint "$ws_rc")"
      if [ -n "$ws_hint" ]; then
        warn "${label}: WebSocket 握手探测异常 (HTTP ${ws_code}，${ws_hint})；若企业代理阻断 WS，Codex 将在 5s 后自动回退 HTTP SSE。"
      else
        warn "${label}: WebSocket 握手探测返回 HTTP ${ws_code}；请检查反向代理是否放行 Upgrade/Connection 头。"
      fi
    fi
    return 0
  }

  diagnose_network_and_config() {
    local clean_origin clean_base_url
    clean_origin="$(trim_trailing_slashes "$APICLOUD_ORIGIN")"
    clean_base_url="$(trim_trailing_slashes "$APICLOUD_BASE_URL")"

    printf "\n%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "%b  APICloud 网络延迟与配置诊断（只读）%b\n" "$C_BOLD" "$C_RESET"
    printf "%b==================================================%b\n" "$C_BLUE" "$C_RESET"

    # 1. Read-only audit of ~/.codex/config.toml (never prints secrets)
    if [ ! -f "$CONFIG_FILE" ] || [ -d "$CONFIG_FILE" ]; then
      warn "未找到 ${CONFIG_FILE}（尚未配置 APICloud；可运行菜单 1-5 完成一键配置）。"
    elif has_nul_bytes "$CONFIG_FILE"; then
      warn "${CONFIG_FILE} 包含非法 NUL 字节，跳过配置审计。"
    else
      local audit_res=""
      audit_res="$(LC_ALL=C awk -v expected_base="$clean_base_url" "${TOML_AWK_LIB}"'
        function trim_slashes(s) {
          sub(/\/+$/, "", s)
          return s
        }
        function parse_positive_toml_int(raw,    v) {
          v = raw
          sub(/^[ \t]+/, "", v)
          sub(/[ \t]*(#.*)?$/, "", v)
          sub(/^\+/, "", v)
          if (v ~ /^(0|[1-9](_?[0-9])*)$/) {
            gsub(/_/, "", v)
            if ((v + 0) > 0) return v
          }
          return ""
        }
        function apply_oai_field(fname, raw_val,    sres, bval) {
          if (fname == "base_url") {
            delete sres
            if (parse_toml_string_value(raw_val, 1, sres)) {
              cur_base_url = trim_slashes(sres["val"])
            } else {
              cur_base_url = ""
            }
          } else if (fname == "model_catalog_url") {
            delete sres
            if (parse_toml_string_value(raw_val, 1, sres)) {
              cur_catalog_url = trim_slashes(sres["val"])
            } else {
              cur_catalog_url = ""
            }
          } else if (fname == "supports_websockets") {
            bval = raw_val
            sub(/^[ \t]+/, "", bval)
            sub(/[ \t]*(#.*)?$/, "", bval)
            ws_ok = (bval == "true") ? 1 : 0
          } else if (fname == "supports_standalone_web_search") {
            bval = raw_val
            sub(/^[ \t]+/, "", bval)
            sub(/[ \t]*(#.*)?$/, "", bval)
            sws_ok = (bval == "true") ? 1 : 0
          } else if (fname == "websocket_connect_timeout_ms") {
            ws_to_digits = parse_positive_toml_int(raw_val)
          }
        }
        function parse_inline_openai_table(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl) {
          sub(/^[ \t]+/, "", raw_tbl)
          if (substr(raw_tbl, 1, 1) != "{") return
          n = length(raw_tbl)
          idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
          cur_seg = ""; done_tbl = 0
          for (i = 2; i <= n; i++) {
            ch = substr(raw_tbl, i, 1)
            if (idq) {
              if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
              if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
              if (substr(raw_tbl, i, 3) == TRI_DQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
              }
              cur_seg = cur_seg ch; continue
            }
            if (isq) {
              if (substr(raw_tbl, i, 3) == TRI_SQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
              }
              cur_seg = cur_seg ch; continue
            }
            if (idq1) {
              if (esc) { esc = 0 }
              else if (ch == BS) { esc = 1 }
              else if (ch == DQ) { idq1 = 0 }
              cur_seg = cur_seg ch; continue
            }
            if (isq1) {
              if (ch == SQ) { isq1 = 0 }
              cur_seg = cur_seg ch; continue
            }
            if (ch == "#") {
              while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
              cur_seg = cur_seg " "
              continue
            }
            tri = substr(raw_tbl, i, 3)
            if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
            if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
            if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
            if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
            if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
            if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
            if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
            if (ch == "}") {
              if (cd == 0) {
                done_tbl = 1
              } else {
                cd--; cur_seg = cur_seg ch; continue
              }
            }
            if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
              gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
              if (cur_seg != "") {
                delete ep
                ecnt = parse_key_path(cur_seg, ep)
                if (ecnt == 1) {
                  vraw = substr(cur_seg, ep["eq_pos"])
                  apply_oai_field(ep[1], vraw)
                }
              }
              cur_seg = ""
              if (done_tbl) break
              continue
            }
            if (ch == "\n" || ch == "\r") {
              cur_seg = cur_seg " "
            } else {
              cur_seg = cur_seg ch
            }
          }
        }
        function parse_inline_model_providers_table(raw_tbl,    n, i, ch, tri, idq, isq, idq1, isq1, esc, bd, cd, qrun, close_cnt, cur_seg, ep, ecnt, vraw, done_tbl) {
          sub(/^[ \t]+/, "", raw_tbl)
          if (substr(raw_tbl, 1, 1) != "{") return
          n = length(raw_tbl)
          idq = 0; isq = 0; idq1 = 0; isq1 = 0; esc = 0; bd = 0; cd = 0
          cur_seg = ""; done_tbl = 0
          for (i = 2; i <= n; i++) {
            ch = substr(raw_tbl, i, 1)
            if (idq) {
              if (esc) { esc = 0; cur_seg = cur_seg ch; continue }
              if (ch == BS) { esc = 1; cur_seg = cur_seg ch; continue }
              if (substr(raw_tbl, i, 3) == TRI_DQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == DQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                idq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
              }
              cur_seg = cur_seg ch; continue
            }
            if (isq) {
              if (substr(raw_tbl, i, 3) == TRI_SQ) {
                qrun = 0
                while (i + qrun <= n && substr(raw_tbl, i + qrun, 1) == SQ) qrun++
                close_cnt = (qrun > 5) ? 5 : qrun
                isq = 0; cur_seg = cur_seg substr(raw_tbl, i, close_cnt); i += close_cnt - 1; continue
              }
              cur_seg = cur_seg ch; continue
            }
            if (idq1) {
              if (esc) { esc = 0 }
              else if (ch == BS) { esc = 1 }
              else if (ch == DQ) { idq1 = 0 }
              cur_seg = cur_seg ch; continue
            }
            if (isq1) {
              if (ch == SQ) { isq1 = 0 }
              cur_seg = cur_seg ch; continue
            }
            if (ch == "#") {
              while (i <= n && substr(raw_tbl, i, 1) != "\n") i++
              cur_seg = cur_seg " "
              continue
            }
            tri = substr(raw_tbl, i, 3)
            if (tri == TRI_DQ) { idq = 1; cur_seg = cur_seg TRI_DQ; i += 2; continue }
            if (tri == TRI_SQ) { isq = 1; cur_seg = cur_seg TRI_SQ; i += 2; continue }
            if (ch == DQ) { idq1 = 1; cur_seg = cur_seg ch; continue }
            if (ch == SQ) { isq1 = 1; cur_seg = cur_seg ch; continue }
            if (ch == "[") { bd++; cur_seg = cur_seg ch; continue }
            if (ch == "]") { if (bd > 0) bd--; cur_seg = cur_seg ch; continue }
            if (ch == "{") { cd++; cur_seg = cur_seg ch; continue }
            if (ch == "}") {
              if (cd == 0) { done_tbl = 1 }
              else { cd--; cur_seg = cur_seg ch; continue }
            }
            if ((done_tbl || ch == ",") && bd == 0 && cd == 0) {
              gsub(/^[ \t\r\n]+|[ \t\r\n]+$/, "", cur_seg)
              if (cur_seg != "") {
                delete ep
                ecnt = parse_key_path(cur_seg, ep)
                if (ecnt == 1 && ep[1] == "OpenAI") {
                  vraw = substr(cur_seg, ep["eq_pos"])
                  parse_inline_openai_table(vraw)
                } else if (ecnt == 2 && ep[1] == "OpenAI") {
                  vraw = substr(cur_seg, ep["eq_pos"])
                  apply_oai_field(ep[2], vraw)
                }
              }
              cur_seg = ""
              if (done_tbl) break
              continue
            }
            if (ch == "\n" || ch == "\r") { cur_seg = cur_seg " " }
            else { cur_seg = cur_seg ch }
          }
        }
        BEGIN {
          init_toml()
          exp_base = trim_slashes(expected_base)
          in_sec = 0; in_mp = 0; in_oai = 0; in_inline_kind = ""; inline_oai_buf = ""
          cur_provider = ""; cur_base_url = ""; cur_catalog_url = ""; ws_ok = 0; sws_ok = 0; ws_to_digits = ""
          st["in_dq"] = 0; st["in_sq"] = 0; st["bracket"] = 0; st["brace"] = 0
        }
        {
          line = $0
          if (NR == 1) sub(/^\357\273\277/, "", line)
          sub(/\r$/, "", line)
          if (in_inline_kind != "") {
            inline_oai_buf = inline_oai_buf "\n" line
            scan_toml_state(line, st)
            if (!st["in_dq"] && !st["in_sq"] && st["bracket"] == 0 && st["brace"] == 0) {
              if (in_inline_kind == "mp") parse_inline_model_providers_table(inline_oai_buf)
              else parse_inline_openai_table(inline_oai_buf)
              in_inline_kind = ""; inline_oai_buf = ""
            }
            next
          }
          in_ml = (st["in_dq"] || st["in_sq"])
          if (!in_ml && st["bracket"] == 0 && st["brace"] == 0) {
            delete hparts
            hcnt = parse_table_header(line, hparts)
            if (hcnt > 0) {
              in_sec = 1
              in_mp = (!hparts["is_arr"] && hcnt == 1 && hparts[1] == "model_providers") ? 1 : 0
              in_oai = (!hparts["is_arr"] && hcnt == 2 && hparts[1] == "model_providers" && hparts[2] == "OpenAI") ? 1 : 0
            } else {
              delete kparts
              kcnt = parse_key_path(line, kparts)
              if (kcnt > 0) {
                raw_v = substr(line, kparts["eq_pos"])
                if (!in_sec && kcnt == 1 && kparts[1] == "model_provider") {
                  delete pres
                  if (parse_toml_string_value(line, kparts["eq_pos"], pres)) cur_provider = pres["val"]
                  else cur_provider = ""
                } else if (in_oai && kcnt == 1) {
                  apply_oai_field(kparts[1], raw_v)
                } else if (in_mp && kcnt == 2 && kparts[1] == "OpenAI") {
                  apply_oai_field(kparts[2], raw_v)
                } else if (!in_sec && kcnt == 3 && kparts[1] == "model_providers" && kparts[2] == "OpenAI") {
                  apply_oai_field(kparts[3], raw_v)
                } else if (!in_sec && kcnt == 1 && kparts[1] == "model_providers") {
                  trim_v = raw_v
                  sub(/^[ \t]+/, "", trim_v)
                  if (substr(trim_v, 1, 1) == "{") {
                    scan_toml_state(line, st)
                    if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                      in_inline_kind = "mp"
                      inline_oai_buf = trim_v
                    } else {
                      parse_inline_model_providers_table(trim_v)
                    }
                    next
                  }
                } else if ((in_mp && kcnt == 1 && kparts[1] == "OpenAI") || (!in_sec && kcnt == 2 && kparts[1] == "model_providers" && kparts[2] == "OpenAI")) {
                  trim_v = raw_v
                  sub(/^[ \t]+/, "", trim_v)
                  if (substr(trim_v, 1, 1) == "{") {
                    scan_toml_state(line, st)
                    if (st["in_dq"] || st["in_sq"] || st["bracket"] > 0 || st["brace"] > 0) {
                      in_inline_kind = "oai"
                      inline_oai_buf = trim_v
                    } else {
                      parse_inline_openai_table(trim_v)
                    }
                    next
                  }
                }
              }
            }
          }
          scan_toml_state(line, st)
        }
        END {
          is_oai_prov = (cur_provider == "OpenAI") ? 1 : 0
          base_match = (is_oai_prov && cur_base_url != "" && cur_base_url == exp_base) ? 1 : 0
          low_base = tolower(cur_base_url)
          is_lb = (is_oai_prov && low_base ~ /^http:\/\/(127\.0\.0\.1|localhost|\[::1\]):[0-9]+(\/|$)/ && index(low_base, "@") == 0) ? 1 : 0
          eff_ok = (is_oai_prov && (base_match || is_lb)) ? 1 : 0
          safe_base = cur_base_url
          gsub(/[^]A-Za-z0-9._:\/[-]/, "", safe_base)
          safe_cat = cur_catalog_url
          gsub(/[^]A-Za-z0-9._:\/[-]/, "", safe_cat)
          printf "%d|%d|%d|%d|%s|%s|%s|%d\n", is_oai_prov, base_match, is_lb, (eff_ok && ws_ok) ? 1 : 0, eff_ok ? ws_to_digits : "", is_lb ? safe_base : "", is_lb ? safe_cat : "", (eff_ok && sws_ok) ? 1 : 0
        }
      ' "$CONFIG_FILE" 2>/dev/null || true)"

      local a_is_oai="${audit_res%%|*}"
      local a_r1="${audit_res#*|}"
      local a_base_ok="${a_r1%%|*}"
      local a_r2="${a_r1#*|}"
      local a_is_lb="${a_r2%%|*}"
      local a_r3="${a_r2#*|}"
      local a_ws_ok="${a_r3%%|*}"
      local a_r4="${a_r3#*|}"
      local a_ws_to="${a_r4%%|*}"
      local a_r5="${a_r4#*|}"
      local a_lb_base="${a_r5%%|*}"
      local a_r6="${a_r5#*|}"
      local a_lb_cat="${a_r6%%|*}"
      local a_sws_ok="${a_r6#*|}"

      if [ "$a_is_oai" != "1" ]; then
        warn "本地配置审计: 当前 model_provider 未指向 APICloud (OpenAI)；建议运行菜单 1-5 完成一键配置。"
      elif [ "$a_base_ok" != "1" ] && [ "$a_is_lb" = "1" ]; then
        local diag_edge_bin=""
        diag_edge_bin="$(find_apicloud_edge_bin 2>/dev/null || true)"
        local diag_st=""
        if [ -n "$diag_edge_bin" ]; then
          diag_st="$(query_edge_status_fields "$diag_edge_bin" || true)"
        fi
        local d_run="0" d_listen="" d_up="" d_route="" d_pop="" d_ch="0" d_zr="0" d_zs="0" d_wh="0"
        if [ -n "$diag_st" ]; then
          d_run="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_listen="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_up="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_route="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_pop="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_ch="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_zr="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_zs="${diag_st%%|*}"; diag_st="${diag_st#*|}"
          d_wh="${diag_st%%|*}"
        fi
        if [ "$d_run" = "1" ]; then
          ok "本地配置审计: 已启用 apicloud-edge 本地加速模式 (${a_lb_base} -> ${d_up:-unknown})。"
          if [ -n "$d_up" ] && [ "$d_up" != "$clean_origin" ]; then
            warn "本地配置审计: apicloud-edge 当前上游 (${d_up}) 与本脚本网关 (${clean_origin}) 不一致，建议运行菜单 a) 重新切换。"
          fi
          local lb_origin=""
          lb_origin="$(extract_loopback_origin "$a_lb_base" || true)"
          if [ -n "$lb_origin" ] && [ "$a_lb_cat" = "${lb_origin}/backend-api/codex/models" ]; then
            ok "本地配置审计: model_catalog_url 已同步指向本地加速地址 (${a_lb_cat})。"
          else
            warn "本地配置审计: model_catalog_url (${a_lb_cat:-未设置}) 未与本地加速地址 (${lb_origin}/backend-api/codex/models) 对齐，建议运行菜单 a) 重新启用。"
          fi
          if [ -n "${HTTPS_PROXY:-}${https_proxy:-}${HTTP_PROXY:-}${http_proxy:-}${ALL_PROXY:-}${all_proxy:-}" ]; then
            local lb_port=""
            lb_port="$(extract_url_port "$a_lb_base")"
            local lb_host=""
            lb_host="$(extract_url_host "$a_lb_base")"
            local np_ok=0
            if host_matches_no_proxy "127.0.0.1" "$lb_port" && host_matches_no_proxy "localhost" "$lb_port"; then
              if [ "$lb_host" = "[::1]" ]; then
                if host_matches_no_proxy "::1" "$lb_port"; then
                  np_ok=1
                fi
              else
                np_ok=1
              fi
            fi
            if [ "$np_ok" = "1" ]; then
              ok "本地配置审计: 当前终端代理已对回环地址 (127.0.0.1/localhost/::1) 放行 NO_PROXY。"
            else
              warn "本地配置审计: 检测到终端代理环境变量但 NO_PROXY 未豁免回环地址 (127.0.0.1/localhost/::1)，本地加速流量可能被代理劫持！"
            fi
          fi
          info "apicloud-edge 运行状态: listen=${d_listen:-unknown} · route=${d_route:-unknown} · CF PoP=${d_pop:-N/A} · /models 命中=${d_ch} · Zstd=${d_zr} 次 (节省 ${d_zs} B) · WS 预热命中=${d_wh}"
        else
          warn "本地配置审计: base_url 指向本地加速地址 (${a_lb_base})，但 apicloud-edge 守护进程未运行或未安装；请运行菜单 a) 启动或切回直连。"
        fi
        if [ "$a_ws_ok" = "1" ]; then
          ok "本地配置审计: supports_websockets = true 已启用。"
        else
          warn "本地配置审计: 未启用 supports_websockets = true（当前多轮将走 HTTP 全量重传；建议重跑菜单 1-5 升级配置）。"
        fi
        if [ "$a_sws_ok" = "1" ]; then
          ok "本地配置审计: supports_standalone_web_search = true 已启用。"
        else
          info "本地配置审计: 未启用 supports_standalone_web_search = true（Codex 0.180+ 可通过菜单 1-5 升级启用独立联网搜索）。"
        fi
        if [ -n "$a_ws_to" ]; then
          ok "本地配置审计: websocket_connect_timeout_ms = ${a_ws_to}。"
        else
          info "本地配置审计: 未设置有效的 websocket_connect_timeout_ms（Codex 默认 15000ms；重跑菜单 1-5 将自动优化为 5000ms）。"
        fi
      elif [ "$a_base_ok" != "1" ]; then
        warn "本地配置审计: [model_providers.OpenAI].base_url 未指向当前网关 (${clean_base_url})；建议重跑菜单 1-5 同步配置。"
      else
        ok "本地配置审计: base_url 已指向当前网关 (${clean_base_url})。"
        if [ "$a_ws_ok" = "1" ]; then
          ok "本地配置审计: supports_websockets = true 已启用。"
        else
          warn "本地配置审计: 未启用 supports_websockets = true（当前多轮将走 HTTP 全量重传；建议重跑菜单 1-5 升级配置）。"
        fi
        if [ "$a_sws_ok" = "1" ]; then
          ok "本地配置审计: supports_standalone_web_search = true 已启用。"
        else
          info "本地配置审计: 未启用 supports_standalone_web_search = true（Codex 0.180+ 可通过菜单 1-5 升级启用独立联网搜索）。"
        fi
        if [ -n "$a_ws_to" ]; then
          ok "本地配置审计: websocket_connect_timeout_ms = ${a_ws_to}。"
        else
          info "本地配置审计: 未设置有效的 websocket_connect_timeout_ms（Codex 默认 15000ms；重跑菜单 1-5 将自动优化为 5000ms）。"
        fi
      fi
    fi

    if ! command -v curl >/dev/null 2>&1; then
      warn "未找到 curl，跳过在线网络诊断。"
      return 0
    fi

    # 2. Dual-path /health & WebSocket reachability probe (respecting NO_PROXY & macOS system proxy hint)
    local target_host="" target_port=""
    target_host="$(extract_url_host "$clean_origin")"
    target_port="$(extract_url_port "$clean_origin")"
    local has_proxy_env=0
    if [ -n "${HTTPS_PROXY:-}${https_proxy:-}${HTTP_PROXY:-}${http_proxy:-}${ALL_PROXY:-}${all_proxy:-}" ]; then
      has_proxy_env=1
    fi
    local proxy_bypassed=0
    if [ "$has_proxy_env" = "1" ] && host_matches_no_proxy "$target_host" "$target_port"; then
      proxy_bypassed=1
    fi

    if [ "${APICLOUD_NO_PROXY:-0}" = "1" ]; then
      probe_health_route "直连路径 (APICLOUD_NO_PROXY=1)" "${clean_origin}/health" "1"
      probe_ws_route "直连路径 (APICLOUD_NO_PROXY=1)" "${clean_base_url}/responses" "1"
    elif [ "$has_proxy_env" = "1" ] && [ "$proxy_bypassed" = "0" ]; then
      probe_health_route "当前代理路径" "${clean_origin}/health" "0"
      probe_health_route "无代理直连对比 (--noproxy '*')" "${clean_origin}/health" "1"
      probe_ws_route "当前代理路径" "${clean_base_url}/responses" "0"
      probe_ws_route "无代理直连对比 (--noproxy '*')" "${clean_base_url}/responses" "1"
    elif [ "$proxy_bypassed" = "1" ]; then
      info "检测到终端代理环境变量，但目标域名 ${target_host} 命中了 NO_PROXY（当前实际直连）。"
      probe_health_route "当前直连路径 (NO_PROXY 命中)" "${clean_origin}/health" "0"
      probe_ws_route "当前直连路径 (NO_PROXY 命中)" "${clean_base_url}/responses" "0"
    else
      if [ "$(uname -s 2>/dev/null || true)" = "Darwin" ] && command -v scutil >/dev/null 2>&1; then
        if scutil --proxy 2>/dev/null | LC_ALL=C grep -qE '(HTTPSEnable|HTTPEnable|SOCKSEnable)[[:space:]]*:[[:space:]]*1'; then
          info "提示：检测到 macOS 系统代理已启用，但当前终端未导出 HTTPS_PROXY/HTTP_PROXY，命令行工具将默认直连。"
        fi
      fi
      probe_health_route "当前直连路径（未检测到终端代理环境变量）" "${clean_origin}/health" "0"
      probe_ws_route "当前直连路径（未检测到终端代理环境变量）" "${clean_base_url}/responses" "0"
    fi
    return 0
  }

  # Single source of truth for Codex preset models (guarded by C9 in verify-cross-stack-contracts.py;
  # reused by both the main menu and menu a) onboarding).
  print_model_preset_lines() {
    printf "  %b1)%b gpt-6.3-astra       %b(默认推荐 · 旗舰推理)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b2)%b gpt-6.2-astra       %b(高精度代码与架构)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b3)%b gpt-6.2-sol         %b(均衡主力)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b4)%b gpt-6.1-sol         %b(快速开发)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b5)%b gpt-6.1-terra       %b(轻量稳健)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
  }

  select_preset_model_by_choice() {
    local pick="$1"
    case "$pick" in
      1) SELECTED_MODEL="gpt-6.3-astra"; return 0 ;;
      2) SELECTED_MODEL="gpt-6.2-astra"; return 0 ;;
      3) SELECTED_MODEL="gpt-6.2-sol"; return 0 ;;
      4) SELECTED_MODEL="gpt-6.1-sol"; return 0 ;;
      5) SELECTED_MODEL="gpt-6.1-terra"; return 0 ;;
      *) return 1 ;;
    esac
  }

  print_menu() {
    local current_model=""
    current_model="$(detect_current_apicloud_model || true)"
    printf "\n%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    printf "%b  Codex APICloud 一键配置工具%b\n" "$C_BOLD" "$C_RESET"
    printf "  %b网关地址: %s%b\n" "$C_DIM" "$APICLOUD_BASE_URL" "$C_RESET"
    if [ -n "$current_model" ]; then
      if ! current_model="$(printf '%s\n' "$current_model" | sanitize_api_key)"; then
        current_model=""
      fi
    fi
    if [ -n "$current_model" ]; then
      printf "  %b当前配置: APICloud (%s)%b\n" "$C_DIM" "$current_model" "$C_RESET"
    fi
    printf "%b==================================================%b\n" "$C_BLUE" "$C_RESET"
    print_model_preset_lines
    printf "  %b6)%b 恢复默认配置        %b(仅移除 APICloud 配置，保留其余配置)%b\n" "$C_YELLOW" "$C_RESET" "$C_DIM" "$C_RESET"
    printf "  %b7)%b 网络延迟与配置诊断  %b(只读检测代理/直连延迟、WS 路径与当前配置)%b\n" "$C_BLUE" "$C_RESET" "$C_DIM" "$C_RESET"
    if is_darwin_arm64; then
      printf "  %ba)%b 本地网络加速        %b(macOS Apple Silicon · apicloud-edge 安装/管理)%b\n" "$C_GREEN" "$C_RESET" "$C_DIM" "$C_RESET"
    else
      printf "  %ba)%b 本地网络加速        %b(仅 macOS Apple Silicon)%b\n" "$C_DIM" "$C_RESET" "$C_DIM" "$C_RESET"
    fi
    printf "  %bq)%b 退出\n" "$C_DIM" "$C_RESET"
    printf "\n"
  }

  SELECTED_KEY=""
  SELECTED_MODEL=""
  print_menu

  # Loop menu prompt on invalid input with whitespace/CR trimming (R2-116)
  while true; do
    CHOICE=""
    if ! read_tty "请选择菜单项 [1-7/a, 默认 1]: " CHOICE; then
      exit 1
    fi
    CHOICE="$(trim_input "$CHOICE")"
    CHOICE="${CHOICE:-1}"

    case "$CHOICE" in
      1|2|3|4|5)
        select_preset_model_by_choice "$CHOICE"
        break
        ;;
      6)
        restore_default_config
        exit $?
        ;;
      7)
        diagnose_network_and_config
        exit $?
        ;;
      a|A)
        manage_apicloud_edge_menu
        exit $?
        ;;
      q|Q|0)
        info "已取消。"
        exit 0
        ;;
      *)
        warn "无效选项: ${CHOICE}（请输入 1-7、a 或 q）。"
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
  if has_usable_tty && [ -z "${APICLOUD_API_KEY:-}" ]; then
    RETRY_401=0
    while [ "${LAST_PROBE_STATUS:-000}" = "401" ] && [ "$RETRY_401" -lt 2 ]; do
      ANS_401=""
      if ! read_tty "API Key 认证失败 (401)，是否立即重新输入？[y/N]: " ANS_401; then
        break
      fi
      ANS_401="$(trim_input "$ANS_401")"
      case "$ANS_401" in
        y|Y|yes|YES)
          RETRY_401=$((RETRY_401 + 1))
          if ! prompt_api_key "1"; then
            exit 1
          fi
          if ! write_apicloud_config "$SELECTED_MODEL" "$SELECTED_KEY"; then
            exit 1
          fi
          validate_connection "$SELECTED_KEY"
          ;;
        *)
          break
          ;;
      esac
    done
  fi
  exit 0
}
