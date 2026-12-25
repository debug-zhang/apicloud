#!/usr/bin/env bash
# Codex APICloud Setup — configuration manager (macOS / Linux)
#
# Run:  bash <(curl --noproxy '*' -fsSL __APICLOUD_ORIGIN__/codex-apicloud-setup.sh)
#
# After launch, pick a menu item:
#   1..7 = switch to an APICloud model   8 = restore default config
#
# Backup/restore, and validation logic are built in; compatible with macOS bash 3.2+ and Linux.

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

  # Read interactive input safely even under `bash <(curl ...)`
  read_tty() {
    local prompt="$1"
    local var_name="$2"
    local input_val=""
    if [ -r /dev/tty ]; then
      printf "%s" "$prompt" > /dev/tty
      IFS= read -r input_val < /dev/tty || return 1
    else
      printf "%s" "$prompt"
      IFS= read -r input_val || return 1
    fi
    eval "$var_name=\"\$input_val\""
  }

  # Extract existing bearer token from ~/.codex/config.toml if present
  detect_existing_key() {
    if [ -f "$CONFIG_FILE" ]; then
      sed -n 's/^[[:space:]]*experimental_bearer_token[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG_FILE" | head -n 1
    fi
  }

  # Escape a string for safe inclusion inside TOML double quotes
  toml_escape() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
  }

  prompt_api_key() {
    local existing_key=""
    if [ -n "${APICLOUD_API_KEY:-}" ]; then
      SELECTED_KEY="$APICLOUD_API_KEY"
      ok "已从环境变量 APICLOUD_API_KEY 读取密钥 (${SELECTED_KEY:0:8}...)"
      return 0
    fi

    existing_key="$(detect_existing_key || true)"
    if [ -n "$existing_key" ] && [ "$existing_key" != "sk-your-apicloud-key" ]; then
      local masked="${existing_key:0:10}..."
      local input_key=""
      read_tty "请输入 APICloud API Key (直接回车沿用当前 ${masked}): " input_key || return 1
      if [ -z "$input_key" ]; then
        SELECTED_KEY="$existing_key"
        return 0
      fi
      SELECTED_KEY="$input_key"
    else
      local input_key=""
      read_tty "请输入 APICloud API Key (sk-...): " input_key || return 1
      SELECTED_KEY="$input_key"
    fi

    # Trim whitespace
    SELECTED_KEY="$(printf '%s' "$SELECTED_KEY" | tr -d '[:space:]')"
    if [ -z "$SELECTED_KEY" ]; then
      err "API Key 不能为空。"
      return 1
    fi
    return 0
  }

  backup_existing_config() {
    mkdir -p "$CODEX_DIR"
    if [ -f "$CONFIG_FILE" ]; then
      # Preserve the very first non-APICloud config as the canonical restore point
      if [ ! -f "$BACKUP_FILE" ]; then
        cp "$CONFIG_FILE" "$BACKUP_FILE"
        chmod 600 "$BACKUP_FILE" 2>/dev/null || true
        info "已备份原始配置至 ${BACKUP_FILE}"
      fi
    fi
  }

  write_apicloud_config() {
    local model="$1"
    local api_key="$2"
    local escaped_key
    escaped_key="$(toml_escape "$api_key")"

    backup_existing_config

    cat > "$CONFIG_FILE" <<TOML
# Managed by APICloud (${APICLOUD_ORIGIN})
model_provider = "OpenAI"
model = "${model}"
model_reasoning_effort = "high"

[model_providers.OpenAI]
base_url = "${APICLOUD_BASE_URL}"
experimental_bearer_token = "${escaped_key}"
model_catalog_url = "${APICLOUD_BASE_URL}/models"
name = "OpenAI"
requires_openai_auth = false
wire_api = "responses"
TOML
    chmod 600 "$CONFIG_FILE" 2>/dev/null || true
    ok "已写入 ${CONFIG_FILE} (model = ${model})"
  }

  validate_connection() {
    local api_key="$1"
    if ! command -v curl >/dev/null 2>&1; then
      warn "未找到 curl，跳过在线连通性检测。"
      return 0
    fi
    info "正在验证 ${APICLOUD_BASE_URL}/models 连通性与 API Key 有效性..."
    local http_code
    http_code="$(curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' \
      --connect-timeout 6 --max-time 12 \
      -H "Authorization: Bearer ${api_key}" \
      -H "User-Agent: codex-cli/0.1.0" \
      "${APICLOUD_BASE_URL}/models" 2>/dev/null || echo "000")"

    if [ "$http_code" = "200" ]; then
      ok "连通性校验通过 (HTTP 200)，现在可直接运行 codex 开始使用。"
    elif [ "$http_code" = "401" ] || [ "$http_code" = "403" ]; then
      warn "认证校验返回 HTTP ${http_code}，请确认 API Key 是否有效或未过期。"
    else
      warn "连通性检测返回 HTTP ${http_code}（配置已保存，如网络受限请检查代理设置）。"
    fi
  }

  restore_default_config() {
    if [ -f "$BACKUP_FILE" ]; then
      cp "$BACKUP_FILE" "$CONFIG_FILE"
      chmod 600 "$CONFIG_FILE" 2>/dev/null || true
      rm -f "$BACKUP_FILE"
      ok "已从备份还原原始 ${CONFIG_FILE}。"
    elif [ -f "$CONFIG_FILE" ]; then
      if grep -q "Managed by APICloud\|base_url = \"${APICLOUD_BASE_URL}\"" "$CONFIG_FILE" 2>/dev/null; then
        rm -f "$CONFIG_FILE"
        ok "已移除 APICloud 配置，恢复 Codex 默认设置。"
      else
        warn "未找到 APICloud 备份且当前 ${CONFIG_FILE} 非本脚本生成，未做修改。"
      fi
    else
      info "当前无 ${CONFIG_FILE}，已是默认配置。"
    fi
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
    printf "  %b8)%b 恢复默认配置        %b(还原备份 / 清除 APICloud 配置)%b\n" "$C_YELLOW" "$C_RESET" "$C_DIM" "$C_RESET"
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
      exit 0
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

  write_apicloud_config "$SELECTED_MODEL" "$SELECTED_KEY"
  validate_connection "$SELECTED_KEY"
  exit 0
}
