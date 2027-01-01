<div align="center">

<img src="./frontend/public/favicon.svg" alt="APICloud Logo" width="72" height="72" />

# APICloud

**面向小型团队内部协作的轻量级自托管 OpenAI 网关**

*Rust & TypeScript Clean-room 架构 · PostgreSQL 19 · Redis 8 · 公益非盈利 · 源码可用*

<p align="center">
  <a href="./README.md">English</a> |
  <strong>简体中文</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.0-d93025?style=flat-square" alt="License" /></a>
  <a href="CLAUDE.md"><img src="https://img.shields.io/badge/Anthropic_Claude-Opted_Out-dc2626?style=flat-square" alt="Anthropic Claude: Opted Out" /></a>
  <a href="https://github.com/debug-zhang/apicloud/actions/workflows/docker-publish.yml"><img src="https://img.shields.io/github/actions/workflow/status/debug-zhang/apicloud/docker-publish.yml?branch=main&style=flat-square&label=GHCR%20Build" alt="GHCR Build" /></a>
  <img src="https://img.shields.io/badge/Rust-1.101%2B-orange?style=flat-square&logo=rust&logoColor=white" alt="Rust" />
  <img src="https://img.shields.io/badge/TypeScript-7.1%2B-3178C6?style=flat-square&logo=typescript&logoColor=white" alt="TypeScript" />
  <img src="https://img.shields.io/badge/PostgreSQL-19-4169E1?style=flat-square&logo=postgresql&logoColor=white" alt="PostgreSQL 19" />
  <img src="https://img.shields.io/badge/Redis-8-DC382D?style=flat-square&logo=redis&logoColor=white" alt="Redis 8" />
</p>

<p align="center">
  <a href="#-项目说明">项目说明</a> •
  <a href="#-核心能力">核心能力</a> •
  <a href="#-系统架构">系统架构</a> •
  <a href="#-快速开始">快速开始</a> •
  <a href="#-客户端接入">客户端接入</a> •
  <a href="#-性能与最佳实践">性能与最佳实践</a> •
  <a href="#-环境变量配置">环境变量</a> •
  <a href="#-本地开发">本地开发</a>
</p>

</div>

---

## 📝 项目说明

**APICloud** 是基于 **Rust** 与 **TypeScript** 构建的轻量级自托管 OpenAI 网关，专为**小型研发团队内部协作**设计。你可以在同一套统一控制台中管理已合法授权的 OpenAI 接入、团队成员权限、路由分组、公平配额护栏、用量统计与脱敏错误诊断。

与面向公网运营或商业化分发的通用多厂商中转站不同，APICloud 出于**公益非盈利与源码可用性质、无任何商业设计**：代码层彻底去除充值钱包、支付网关、订单流水与套餐售卖功能，虚拟 USD 周期额度仅用于防止个别脚本或突发流量耗尽团队内部共享资源，不涉及任何真实资金流。

> [!IMPORTANT]
> - 本项目仅面向**合法授权的私有化部署与小型团队内部协作场景**，用于组织内部鉴权、OpenAI 路由管理、用量统计与非盈利性质的公平配额管控。
> - 使用者必须合法取得上游 API Key、账号、模型服务或接口权限，并严格遵守上游服务条款及所在司法辖区的适用法律法规。
> - 本项目以**公益非盈利、源码可用**为初衷，不包含任何支付、充值、售卖或分销返佣功能。
> - 成员自助注册强制受管理员在数据库中配置的组织邮箱域名白名单约束（未配置时默认拒绝注册），不面向公众匿名开放。

<!-- -->

> [!WARNING]
> 本项目**并非为**公网生成式 AI 服务或商业 API 转售中转站而设计，亦不建议用于任何对外商业运营。如使用者自行将其面向公众提供生成式人工智能服务，须严格遵守[《生成式人工智能服务管理暂行办法》](http://www.cac.gov.cn/2023-07/13/c_1690898327029107.htm)等监管要求，自行完成所在司法辖区规定的备案、许可、内容安全、实名认证、日志留存、税务与上游授权等全部合规义务。

---

## ✨ 核心能力

| 能力领域 | 核心功能 |
| :--- | :--- |
| **OpenAI & Codex 全协议** | 完整支持 Responses API（HTTP SSE 流式、非流式、`/compact`、`/input_tokens`、支持 `previous_response_id` 增量的双向 WebSocket）、Chat Completions 自动桥接、预压缩零拷贝（`br`/`gzip`/`zstd`）与被动 `models-etag` 清单缓存、`>= 16 KiB` 非 `/compact` 自动 zstd 上行压缩、Embeddings、Images 与 Alpha Search |
| **高性能调度与容错** | 无锁 `ArcSwap` 路由快照、FIFO 粘性会话队列、Efraimidis–Spirakis 加权 Top-K 调度、`CapacityShed` 隔离与过载逃逸、代理 WAF 冷却与同代理并发分散、高报错账号自适应软降并发、后台流量分配比例试算 |
| **无资金流配额治理** | 基于自然周期的虚拟 USD 公平限额（**1d**：`00:00–23:59`，**7d**：`周一 00:00–周日 23:59`；`NULL` = 不限，`0` = 禁调），经 Redis 8 定点整数微元（`10^-8` USD）Lua 脚本 2–3 RTT 原子执行，并内置后台 **分组 1d/7d 配额规划与批量应用** |
| **三级团队权限（RBAC）** | 单一控制台覆盖三级角色：**普通成员**（自助密钥管理、Codex CLI 配置生成、个人用量与错误诊断）、**TL**（严格只读 `GET` 团队看板）、**超级管理员**（全站配置、团队/分组/号池管理与审计日志） |
| **连接池稳定性与观测** | 按账号与出口代理隔离的 HTTP/2（300s 空闲复用、`TCP_NODELAY`、30s / 256 条有界 SSRF-safe DNS 缓存）与 WebSocket 连接池（主动保活、H2 突发折叠与自动降级）、OAuth 防风控对齐（指纹剥离、OS Profile 与隔离基础设施 Cookie）、SSE/WS 渐进式首帧提交（1.2s 故障观察窗，兼顾低延迟与瞬时切换）、全局及单账号 5h/7d 与扩展配额水位自动暂停、非 SLA / pre-header `499` 审计分层与全视图错误诊断详情 |
| **统一 Material 3 控制台** | 内嵌 React 19 + Tailwind CSS v4 **Luminescent Spatial M3** 界面（浅色 / 纯暗黑双主题），支持 `⌘K` 全局命令面板、账号池内联状态/可调度开关、代理到期日管理与快捷批量导入、3 步可分享 OAuth PKCE 授权及运行时日志级别热切换 |

### 支持协议与接口端点

| 协议类型 | 常用端点 |
| :--- | :--- |
| **Responses（HTTP / SSE）** | `POST /v1/responses`、`/v1/responses/compact`、`/v1/responses/input_tokens`、`/backend-api/codex/responses` |
| **Responses（WebSocket）** | `GET /v1/responses`（WebSocket 升级、隔离 `ctx_pool`、多候选故障转移、每轮独立结算） |
| **Chat Completions** | `POST /v1/chat/completions`（自动转换 Responses SSE/JSON 与原生透传） |
| **模型清单** | `GET /v1/models`、`GET /v1/models/{model}`、`GET /backend-api/codex/models`（按分组隔离 Singleflight 缓存） |
| **多模态与搜索** | `POST /v1/embeddings`、`POST /v1/images/generations`、`POST /v1/images/edits`、`POST /v1/alpha/search` |
| **自助用量与错误查询** | `GET /v1/usage`、`GET /v1/usage/errors` |

### 为什么适合小型团队自托管？

- **极低服务器成本**：单 Rust 静态二进制 + 内嵌前端，Docker 稳态内存占用极低（`linux/amd64` + `tikv-jemallocator`），入门级 VPS 即可轻松运行。
- **零拷贝低延迟热路径**：单遍 `bytes::Bytes` 解析、`memchr` SSE 扫描、`BodyMemoryBudget` 内存守卫与 PostgreSQL `UNNEST` 事务微批落库，高并发编程会话下尾延迟稳定。
- **零商业包袱**：无钱包、无支付回调、无计费工单，专注让小团队稳定、公平、安全地协作使用 OpenAI 能力。

---

## 🏗 系统架构

```mermaid
flowchart TB
    Client["团队客户端 (Codex 官方客户端 / OpenAI SDK)"] --> Ingress["APICloud 内部网关 (Axum 0.8 + Tokio)"]

    subgraph Core["Rust 数据面与控制面"]
        Ingress --> Auth["客户端白名单 · L1 Moka 缓存 · BodyMemoryBudget"]
        Auth --> Quota["Redis 8 原子 Lua 公平限额 (10^-8 USD 整数微元)"]
        Quota --> Sched["四层调度器 (ArcSwap + FIFO 粘性队列 + 过载逃逸 + 自适应并发)"]
        Sched --> Pool["账号/代理隔离连接池 (HTTP/2 + WSS · 主动保活)"]
        Pool --> Batch["事务微批结算器 (UNNEST + quota_reset_at 围栏)"]
    end

    Pool --> Proxy["可选静态出口代理 (HTTP / HTTPS / SOCKS5)"]
    Proxy --> OpenAI["已授权 OpenAI 上游服务"]

    Quota <--> Redis[("Redis 8\nLua 配额 · 并发槽 · Pub/Sub")]
    Batch --> PG[("PostgreSQL 19\n按月分区表 · 系统配置 · 审计日志")]
    Ingress -.-> UI["内嵌 React 19 + Tailwind v4 控制台\n(Material 3 浅色 / 纯暗黑双主题)"]
```

---

## ⚡ 快速开始

### Docker Compose 一键部署（推荐）

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
```

编辑 `.env`，填写 `POSTGRES_PASSWORD`、`REDIS_PASSWORD`、`JWT_SECRET`、`ENCRYPTION_KEY`、`ADMIN_EMAIL`、`ADMIN_PASSWORD`，随后启动：

```bash
docker compose up -d
```

> **提示**：仓库已通过 GitHub Actions 自动构建并推送预编译 `linux/amd64` 镜像至 `ghcr.io/debug-zhang/apicloud:0.2.2` 与 `ghcr.io/debug-zhang/apicloud:latest`，并将 macOS Apple Silicon（`arm64`）`apicloud-edge` 预编译产物（`manifest.json`、`SHA256SUMS.txt` 与含 ad-hoc 签名二进制的 `.tar.gz` 压缩包）随 GitHub Release 同步发布。

健康与就绪检查：

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.2.2"}

curl -fsS http://127.0.0.1:8080/readyz
# {"postgres":"ok","redis":"ok","status":"ready","version":"0.2.2"}
```

### 团队首次初始化步骤

1. 打开 `http://127.0.0.1:8080/login`，使用 `.env` 中的初始超管账号登录。
2. **配置组织邮箱白名单**：进入 **系统设置与调度**，填写允许自助注册的组织/团队邮箱域名（写入 PostgreSQL 持久化，留空时默认关闭注册）。
3. **配置代理与路由分组**：按需添加静态出口代理（支持多行「快捷添加」）并创建路由分组。
4. **接入已授权的团队账号**：进入 **OpenAI 账号池**，按 3 步 OAuth PKCE 流程完成接入并绑定到对应路由分组。
5. **创建团队**：进入 **团队与 TL 管理**，配置入队策略、默认路由池与默认每周公平限额，按需指派只读团队 TL。

---

## 🔌 客户端接入

### Codex CLI（`~/.codex/config.toml`）

```toml
model_provider = "OpenAI"
model = "gpt-6.3-astra"
model_reasoning_effort = "high"

[model_providers.OpenAI]
base_url = "https://your-team-apicloud.example/v1"
experimental_bearer_token = "sk-your-generated-key"
model_catalog_url = "https://your-team-apicloud.example/backend-api/codex/models"
name = "OpenAI"
requires_openai_auth = false
supports_websockets = true
websocket_connect_timeout_ms = 5000
wire_api = "responses"
```

或直接运行内置的一键配置脚本（macOS / Linux），无损合并写入 `~/.codex/config.toml`（保留已有 MCP、profiles 等其他配置，隐藏输入密钥不留命令历史，支持 1–5 切换模型、6 一键还原、7 只读网络与配置诊断及 `a` 选项管理 macOS Apple Silicon `apicloud-edge` 本地加速）：

```bash
bash <(curl -fsSL 'https://your-team-apicloud.example/codex-apicloud-setup.sh')
```

> [!TIP]
> **为什么强烈建议开启 `supports_websockets = true`**：Codex CLI 对自定义 `[model_providers.*]` 默认关闭 WebSocket（`false`），会导致每轮对话通过 HTTP SSE 重复上传数 MB 完整上下文。显式开启 `supports_websockets = true` 后，多轮会话自动切换至持久 `wss://` 长连接并按 `previous_response_id` 增量发送（单轮上行体积减少 99%+）；若遇企业防火墙拦截 WS，客户端仍会自动降级回 HTTP SSE。

### macOS Apple Silicon 本地网络加速（`apicloud-edge`，可选）

针对跨境网络冷建连偏慢或本机代理抖动的 macOS Apple Silicon（`arm64`）开发机，仓库提供独立单二进制本地回环加速器（`edge/`，零 Codex Plugin / 零 MCP，默认监听 `127.0.0.1:18789`）：

- **热连接池与单槽热 TLS 隧道预建**：持久 HTTP/2 热池（`900s` 空闲 + `25s` H2 `PING`，对源站零 `/health` 噪音）、按路由隔离的 TLS 1.3 会话缓存（纯 `rustls` + `ring`，同路由 H2/WS 复用）、RFC 8305 Happy Eyeballs 并发建连，以及启动自动预热 / `/models` 触发 / 消费后即时补槽的单槽 `TCP + Proxy (HTTP CONNECT / SOCKS5h) + TLS 1.3 (ALPN=http/1.1)` 热隧道，让 Codex 的 `wss://` 轮次跳过冷握手延迟且不占任何服务端并发槽。
- **透明单帧 Zstd 上行与门禁安全 `/models` SWR 缓存**：对 17 条 JSON POST 路由的 `8 KiB–16 MiB` 请求自动启用单帧 `zstd` 压缩（遇 `415` 无感明文重试，且所有可缓冲 JSON POST 均支持 0-byte 建连故障转移），冷缓存 `/models` 走 Singleflight 去重并在本地完成 `zstd → gzip/identity` 转码，`< 1 ms` 响应 `/v1/models` 与 `/backend-api/codex/models`（支持客户端 `If-None-Match` 304 并在遇到 `401` 或权限 `403` 时跨端点即时驱逐）。
- **macOS 自动选路与防劫持安全护栏**：原生解析 `scutil --proxy` 与环境变量代理、双层防环（含 `508`）、启用前通过原生 TCP 四元组探针检测是否被本机透明代理劫持，随后使用 `toml_edit` 无损切换 `~/.codex/config.toml` 双 URL（`base_url` + `model_catalog_url`），支持零中断 `reload`（`SIGHUP`；路由拓扑未变时保留热连接池与缓存）并由 `launchd`（`io.apicloud.edge`）常驻托管。

可直接运行 `codex-apicloud-setup.sh` 选择菜单 `a)` 一键安装并启用，或安装后使用命令行管理：

```bash
apicloud-edge enable --upstream https://your-team-apicloud.example
apicloud-edge status
apicloud-edge reload
apicloud-edge bench
apicloud-edge doctor
apicloud-edge disable
```

> **团队自托管分发镜像**：可在网关 Nginx 下按需挂载只读 `/downloads/manifest.json`（`no-cache`）与不可变版本包 `apicloud-edge-*-darwin-arm64.tar.gz`（`immutable`，见 [deploy/nginx.conf.example](deploy/nginx.conf.example) 中的可选注释块）；未配置时脚本遇到 `404` 会自动回退至 GitHub Releases。

### OpenAI SDK（Python）

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://your-team-apicloud.example/v1",
    api_key="sk-your-generated-key",
)

resp = client.responses.create(
    model="gpt-5.4",
    input="总结零拷贝流式转发的核心优势。",
)
print(resp.output_text)
```

---

## 🚀 性能与最佳实践

APICloud 内置了面向高频编程会话的低延迟数据面优化，并可与现代 Linux + Nginx 1.30+ 边缘协议栈配合进一步压低端到端延迟。

### 网关内置低延迟特性

| 层级 | 默认机制 | 性能收益 |
| :--- | :--- | :--- |
| **Codex WebSocket 持久传输** | 完整 `GET /v1/responses` WSS 代理 + 每桶 8 条热连接 `UpstreamWsPool` + 握手后投机预拨号 | 配合 `supports_websockets = true` 消除每轮建连握手与数 MB 完整历史重传，并隐藏 400–800ms 冷代理+WSS 建连耗时 |
| **SSE / WS 渐进式首帧提交** | 收到 `>= 2` 条暂存事件且包含进度生命周期帧（`response.in_progress` / `response.output_item.added`）后经 `1.2s` 故障观察窗提交（`response.output_item.done` 0ms 立即提交） | 消除高推理模式下 6–19s 的白屏静默等待，同时完整保留瞬时故障切换与精准首字超时语义 |
| **预压缩零拷贝模型缓存** | 单飞防击穿 `models_encoded_l1`（严格 RFC 9110 `Accept-Encoding` 缓存 `br`/`gzip`/`zstd` + 编码隔离强 `ETag`/`304` + 后台预热） | 将 ~800 KB 模型目录压至 ~48 KB，`O(1)` 零拷贝直出并消除失效瞬间并发压缩抖动 |
| **双向 Zstd/Gzip 请求压缩与解压** | 对 `>= 16 KiB` 非 `/compact` 的 OAuth 请求自动启用 zstd level 1 上行压缩（上游拒绝时无损回退），同时支持入站 `Content-Encoding: zstd` / `gzip` 安全有界解压（锁定 zstd 解压窗口 + 严格防 Zip Bomb 上限与内存预算） | 低 CPU 开销下将中大型 HTTP SSE 上行体积压缩 70–85%，打通客户端/加速层与上游双向压缩链路 |
| **低延迟套接字与连接池** | Axum 入站 `backlog=4096` + 每连接 `TCP_NODELAY`；上游 `pool_idle_timeout=300s`、`pool_max_idle_per_host=32`、`TCP_NODELAY`、`30s` / `256` 条有界 SSRF-safe DNS 缓存 | 跨越思考间隙保持热 HTTP/2 与 SOCKS5 连接复用，避免重连时的阻塞 DNS 解析开销 |

### 生产级 Nginx 反向代理参考配置（推荐 Nginx 1.30+ 稳定版）

生产环境建议在 [deploy/nginx.conf.example](deploy/nginx.conf.example) 基础上升级至 **官方 Nginx 1.30+ 稳定版**，并开启上游长连接复用、原生 HTTP/3 QUIC 与大尺寸内存请求缓冲：

```nginx
# /etc/nginx/conf.d/apicloud.conf
# 关键：将空 $http_upgrade 映射为 ""（绝不要写 close），否则每次普通 HTTP/SSE POST 都会断开上游 keepalive 连接池！
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      "";
}

upstream apicloud_backend {
    server 127.0.0.1:8080;
    keepalive 128;
    keepalive_requests 50000;
    keepalive_timeout 120s;
}

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    # 启用 HTTP/3 QUIC 须在宿主机与云防火墙放行 UDP/443。
    # 每个 ip:port 仅允许在单一 server 中声明 reuseport（推荐放在下方 default_server 黑洞块；
    # 若未配置独立黑洞块，请在这两条 quic 监听末尾追加 reuseport）。
    listen 443 quic;
    listen [::]:443 quic;
    http2 on;
    http3 on;
    quic_gso on;
    quic_retry on;
    http2_max_concurrent_streams 512;

    server_name your-team-apicloud.example;
    server_tokens off;

    ssl_certificate     /etc/letsencrypt/live/your-team-apicloud.example/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/your-team-apicloud.example/privkey.pem;
    ssl_protocols       TLSv1.2 TLSv1.3;
    add_header Alt-Svc 'h3=":443"; ma=86400' always;

    # 为大型 Codex 请求提供 8 MiB 内存读缓冲（同时避免开启请求缓冲的路由落盘临时文件）
    client_max_body_size 256m;
    client_body_buffer_size 8m;
    http2_body_preread_size 256k;
    ssl_buffer_size 4k;
    # 源站保持 `ssl_early_data` 默认关闭（off）：0-RTT 重放安全说明见下方 TLS 提示。

    # 客户端 IP 头约定（下方全部三个 location 必须保持同一种模式，不可混用）：
    # - 直连（非 CDN）vhost（下方默认写法）：用 $remote_addr 覆盖 X-Real-IP / X-Forwarded-For，
    #   并显式清空 CF-Connecting-IP "" 以防止客户端伪造请求头。
    # - 位于受信任 CDN 后（如 Cloudflare，且防火墙已严格限制仅放行 CDN 回源 IP）：
    #   在 `.env` 配置 `PROXY_IP_HEADER=cf-connecting-ip`，并将每个 location 中的这 3 行互斥替换为：
    #     proxy_set_header CF-Connecting-IP $http_cf_connecting_ip;
    #     proxy_set_header X-Real-IP        $http_cf_connecting_ip;
    #     proxy_set_header X-Forwarded-For  $http_cf_connecting_ip;

    # 不可变哈希前端静态资源允许缓冲
    location ^~ /assets/ {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Connection        "";
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";
        proxy_buffering on;
        proxy_buffers 16 64k;
    }

    # 预压缩模型目录端点允许缓冲（须同步透传真实客户端 IP 头以执行 API Key IP 规则）
    location ~ ^/(?:v1/models|models|backend-api/codex/models)$ {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Connection        "";
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";
        proxy_buffering on;
        proxy_buffers 16 64k;
    }

    # SSE 零缓冲流式转发与长连接 WebSocket
    location / {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Upgrade           $http_upgrade;
        proxy_set_header Connection        $connection_upgrade;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";

        proxy_socket_keepalive on;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 1800s;
        proxy_send_timeout 1800s;
    }
}
```

> [!TIP]
> **TLS 1.3 会话复用、0-RTT 安全与隐身加固**：
> - 在 OpenSSL 3 下设置 `ssl_session_tickets off` 会导致 TLS 1.3 会话复用失效。建议启用 `ssl_session_tickets on`，但务必将 3 把 80 字节密钥存放在纯内存 `tmpfs`（如 `/run/nginx-tls-tickets/`）并配合 `systemd` 定时器每 12 小时自动轮换（保持 36 小时前向保密 PFS），避免静态密钥落盘。
> - 源站 Nginx 保持 `ssl_early_data` 默认关闭（`off`）：APICloud 已内置 RFC 8470 纵深防重放守卫（当反代透传 `Early-Data: 1` 且为非幂等请求或 WebSocket 升级时返回 `425 Too Early`），但若源站裸开 `ssl_early_data on` 而未透传 `Early-Data $ssl_early_data`，该守卫将被绕过，使 `POST /v1/responses` 与写操作 `/api/v1/*` 暴露于重放攻击。若确实需要对安全 `GET`/`HEAD` 启用 0-RTT，优先在 CDN 边缘开启（或在源站同时透传 `proxy_set_header Early-Data $ssl_early_data;` 并确保非 `GET`/`HEAD` 拒绝并返回 `425`）。
> - 配置同时覆盖 IPv4/IPv6 TCP 与 QUIC 的默认黑洞 `server`（`listen 443 ssl default_server reuseport backlog=8192 fastopen=256;`、`listen [::]:443 ssl default_server reuseport backlog=8192 fastopen=256;`、`listen 443 quic default_server reuseport;`、`listen [::]:443 quic default_server reuseport;`）并启用 `ssl_reject_handshake on;`，直接丢弃未知 SNI 与直扫 IP 探测（每个 `ip:port` 的 `reuseport` 统一声明在此黑洞块，业务 vhost 不再重复声明）。

### Linux 宿主机、容器与边缘路由建议

- **BBR + 低队列 `sysctl` 调优**：启用 `net.core.default_qdisc=fq`、`net.ipv4.tcp_congestion_control=bbr`、`net.ipv4.tcp_notsent_lowat=16384`（压低 H2/SSE 内核发送队列堆积）、`net.ipv4.tcp_slow_start_after_idle=0` 与 `net.core.somaxconn=16384`。注意多队列（`mq`）虚拟网卡不会自动替换已生效的 `fq_codel`，需通过 `tc qdisc show dev eth0` 核实并在开机服务中为各队列挂载 `fq pacing`。
- **单机专属零 NAT 容器模式（可选）**：专属单机网关可将 `apicloud`、PostgreSQL 19 与 Redis 8 切至 `network_mode: host`，消除 `docker-proxy`/veth/SNAT 额外跳数并直接继承宿主机 TCP 调优——**前提是三者严格仅绑定 `127.0.0.1`（APICloud 须显式设 `SERVER_HOST=127.0.0.1`，切勿仅设 `BIND_HOST`；端口 `8080`/`5432`/`6379`）且由宿主机/云防火墙兜底拦截外部访问**，并同步配置 `TRUST_PROXY_HEADERS=true`、`TRUSTED_PROXY_CIDRS=127.0.0.1/32,::1/128` 与 `PROXY_IP_HEADER`。
- **CDN 代理与直连路由权衡**：主域名建议保持在 CDN/WAF 后（开启 HTTP/3、安全 `GET`/`HEAD` 边缘 0-RTT、H2 优先级、Brotli、WebSockets 与免费 **Smart Tiered Caching** 智能分层缓存，使远端边缘经近源上层节点复用 H2 回源）以隐藏源站 IP 并吸收扫描与 DDoS。注意部分免费 CDN 的 Anycast 可能将未挂代理的跨境直连绕道至远端节点；与其直接把源站 443 裸奔开放给 `0.0.0.0/0`，更推荐结合团队代理节点、办公网固定 IP 白名单入口或独立无状态中转机做权衡。
- **上游出口代理与账号池卫生**：静态 SOCKS5/HTTPS 出口代理建议靠近网关宿主机部署以降低 TCP RTT；单代理建议绑定 `≤ 5` 个 OAuth 账号，并避免频繁更换活跃 OAuth 账号的 `proxy_id`。

---

## ⚙ 环境变量配置

完整示例见 [deploy/.env.example](deploy/.env.example)。

| 环境变量 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `SERVER_HOST` / `SERVER_PORT` | 否 | `127.0.0.1` / `8080` | 二进制进程实际读取的 HTTP 监听地址与端口（裸二进制默认 `127.0.0.1`；Docker 镜像与默认 bridge `docker-compose.yml` 均内置 `ENV SERVER_HOST=0.0.0.0`，因此使用容器 `network_mode: host` 时**必须显式设置 `SERVER_HOST=127.0.0.1`**） |
| `BIND_HOST` | 否 | `127.0.0.1` | 仅用于默认 Docker Compose bridge `ports:` 宿主机端口映射绑定地址（二进制进程本身不读取） |
| `TZ` | 否 | `Asia/Shanghai` | `1d` / `7d` 自然周期限额计算时区 |
| `RUST_LOG` | 否 | `info` | 初始日志级别（支持后台免重启热切换） |
| `BODY_MEMORY_BUDGET_MB` / `MAX_BODY_SIZE_BYTES` | 否 | `512` / `268435456` | 全局在途请求体内存预算上限与单请求体上限（`256 MiB`） |
| `API_KEY_PREFIX` / `JWT_EXPIRE_HOUR` / `PARTITION_RETENTION_MONTHS` | 否 | `sk-` / `24` / `12` | 生成 API Key 前缀、JWT 有效期（小时）与按月日志分区留存月数 |
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | 是 | — | PostgreSQL 19 数据库连接凭据（`DATABASE_MAX_CONNECTIONS` 在 Compose 中默认 `50`，裸二进制默认 `25`） |
| `REDIS_PASSWORD` | 是 | — | Redis 8 鉴权密码 |
| `JWT_SECRET` | 是 | — | 64 位十六进制密钥（`openssl rand -hex 32` 生成） |
| `ENCRYPTION_KEY` | 是 | — | 64 位十六进制 AES-256-GCM 密钥（加密存储的令牌与代理密码） |
| `ADMIN_EMAIL` / `ADMIN_PASSWORD` | 是 | — | 首次启动自动初始化的超级管理员账号 |
| `TRUST_PROXY_HEADERS` | 否 | `false` | 是否信任反向代理转发请求头（仅在受信任的 Nginx/Cloudflare 后设为 `true`） |
| `TRUSTED_PROXY_CIDRS` / `PROXY_IP_HEADER` | 否 | *(空)* | 可选受信任代理 CIDR 列表与唯一权威客户端 IP 头（如 `cf-connecting-ip` 或 `x-real-ip`） |
| `CORS_ALLOWED_ORIGINS` | 否 | *(空)* | 可选跨域 Origin 白名单（逗号分隔；同源访问无需配置） |
| `PUBLIC_BASE_URL` | 否 | *(空)* | 可选规范公网根地址（用于生成一键配置脚本链接） |
| `AUTH_EMAIL_VERIFICATION_MODE` | 否 | `smtp` | 邮箱验证模式：`smtp` 真实发信，`dev_log` 本地开发日志输出 |
| `SMTP_HOST` / `SMTP_PORT` / `SMTP_USERNAME` / `SMTP_PASSWORD` / `SMTP_FROM` | 否 | `587` | 可选 SMTP 配置（用于注册验证码发信） |

> **安全说明**：允许注册的组织邮箱域名**绝不**硬编码或存放在 `.env` 中，统一由超级管理员在后台 **系统设置与调度** 中配置并持久化写入 PostgreSQL。

---

## 📂 目录结构

```text
apicloud/
├── backend/
│   ├── crates/
│   │   ├── apicloud-core/        # 配置、定价核算、客户端门禁、AES/JWT、校验工具
│   │   ├── apicloud-db/          # SQLx PostgreSQL 19 连接池、内嵌迁移、事务微批落库与按月分区管理
│   │   ├── apicloud-redis/       # 原子 Lua 限额/并发脚本与 Pub/Sub 集群广播
│   │   ├── apicloud-scheduler/   # ArcSwap 快照、FIFO 粘性队列、过载逃逸、自适应并发
│   │   ├── apicloud-openai/      # 隔离 HTTP/WSS 连接池、协议转换、错误分类器、OAuth PKCE
│   │   └── apicloud-server/      # Axum 0.8 网关、三级 RBAC API 与全栈 E2E 测试
│   └── migrations/               # 内嵌 SQL 数据库迁移脚本
├── frontend/                     # React 19 + TypeScript 7.1 + Tailwind CSS v4 + Vite 8 + Vitest 4
├── edge/                         # 独立 Rust macOS Apple Silicon 本地网络加速器（`apicloud-edge`）
├── deploy/                       # 本地自建 Dockerfile、CI 打包用 Dockerfile.prebuilt、Nginx 与 Compose 模板
├── scripts/                      # 跨栈契约校验（C1–C10）、预推检查与覆盖率门禁脚本
└── .github/workflows/            # CI 验证、GHCR 镜像构建推送、Trivy 扫描与定期安全审计
```

---

## 🛠 本地开发

### 环境依赖

- **Rust** `1.101+`（含 `clippy` 与 `rustfmt`）及原生编译链（`cmake`、`clang`、`make`、`perl`）
- **Node.js** `26+` 与 **pnpm** `10+`
- **Docker**（PostgreSQL 19 + Redis 8）

### 常用命令

```bash
# 启动本地 PostgreSQL 19 与 Redis 8
make dev-deps

# 启动 Rust 后端（自动执行内嵌迁移）
make dev-backend

# 启动 Vite 前端开发服务
make dev-frontend

# 运行静态检查（clippy、tsc）、Rust/前端测试与前端生产构建
make lint
make test
make build-frontend

# 运行跨栈契约检查（C1–C10，含 frontend/dist）与预推门禁
python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist
# pre-push-verify.sh 默认连接 apicloud_test 库；传 --frontend 以同时执行前端校验与 dist 检查
TEST_DATABASE_URL="postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud" \
TEST_REDIS_URL="redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15" \
APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1 \
./scripts/pre-push-verify.sh --frontend
```

---

## 🙏 致谢与开源许可

- 本 README 描述 `v0.2.2` 版本（当前 `main` 源码树；完整版本演进请参考 `git log` 或 GitHub Releases）。
- OpenAI 协议兼容实践参考了开源社区的相关经验（含 [sub2api](https://github.com/Wei-Shaw/sub2api) 与 [new-api](https://github.com/QuantumNous/new-api)）。
- 本项目采用 **MIT + NO CLAUDE License（MITNC-1.0）**，详见 [LICENSE](LICENSE)、[CLAUDE.md](CLAUDE.md) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
