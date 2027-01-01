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
| **OpenAI & Codex 全协议** | 完整支持 Responses API（HTTP SSE 流式、非流式、`/compact`、`/input_tokens`、双向 WebSocket）、Chat Completions 自动桥接、被动 `models-etag` 清单缓存、Embeddings、Images 与 Alpha Search |
| **高性能调度与容错** | 无锁 `ArcSwap` 路由快照、FIFO 粘性会话队列、Efraimidis–Spirakis 加权 Top-K 调度、`CapacityShed` 隔离与过载逃逸、代理 WAF 冷却与同代理并发分散、高报错账号自适应软降并发、后台流量分配比例试算 |
| **无资金流配额治理** | 基于自然周期的虚拟 USD 公平限额（**1d**：`00:00–23:59`，**7d**：`周一 00:00–周日 23:59`；`NULL` = 不限，`0` = 禁调），经 Redis 8 定点整数微元（`10^-8` USD）Lua 脚本 2–3 RTT 原子执行，并内置后台 **分组 1d/7d 配额规划与批量应用** |
| **三级团队权限（RBAC）** | 单一控制台覆盖三级角色：**普通成员**（自助密钥管理、Codex CLI 配置生成、个人用量与错误诊断）、**TL**（严格只读 `GET` 团队看板）、**超级管理员**（全站配置、团队/分组/号池管理与审计日志） |
| **连接池稳定性与观测** | 按账号与出口代理隔离的 HTTP/2 与 WebSocket 连接池（主动保活、H2 突发折叠与自动降级）、OAuth 防风控对齐（指纹剥离、OS Profile 与隔离基础设施 Cookie）、首字暂存与超时切换、全局及单账号 5h/7d 与扩展配额水位自动暂停、非 SLA / pre-header `499` 审计分层与全视图错误诊断详情 |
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

> **提示**：仓库已通过 GitHub Actions 自动构建并推送预编译 `linux/amd64` 镜像至 `ghcr.io/debug-zhang/apicloud:latest`。

健康与就绪检查：

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.2.0"}

curl -fsS http://127.0.0.1:8080/readyz
# {"postgres":"ok","redis":"ok","status":"ready","version":"0.2.0"}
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
wire_api = "responses"
```

或直接运行内置的一键配置脚本（macOS / Linux），无损合并写入 `~/.codex/config.toml`（保留已有 MCP、profiles 等其他配置，隐藏输入密钥不留命令历史，支持 1–7 切换模型与 8 一键还原）：

```bash
bash <(curl -fsSL 'https://your-team-apicloud.example/codex-apicloud-setup.sh')
```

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

## ⚙ 环境变量配置

完整示例见 [deploy/.env.example](deploy/.env.example)。

| 环境变量 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `BIND_HOST` / `SERVER_PORT` | 否 | `127.0.0.1` / `8080` | 服务监听地址与端口 |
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

- 本 README 描述当前源码树的功能状态。
- OpenAI 协议兼容实践参考了开源社区的相关经验（含 [sub2api](https://github.com/Wei-Shaw/sub2api) 与 [new-api](https://github.com/QuantumNous/new-api)）。
- 本项目采用 **MIT + NO CLAUDE License（MITNC-1.0）**，详见 [LICENSE](LICENSE)、[CLAUDE.md](CLAUDE.md) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
