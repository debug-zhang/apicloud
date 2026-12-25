<div align="center">

# APICloud

**高性能纯 OpenAI API 中转与团队额度管控平台**

*Rust & TypeScript Clean-room 架构 · PostgreSQL 19 · Redis 8 · 无资金流团队治理*

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-d93025?style=flat-square)](LICENSE)
[![Build](https://img.shields.io/github/actions/workflow/status/debug-zhang/apicloud/docker-publish.yml?branch=main&style=flat-square&label=GHCR%20Build)](https://github.com/debug-zhang/apicloud/actions/workflows/docker-publish.yml)
[![Rust](https://img.shields.io/badge/Rust-1.101%2B-orange?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-7.1%2B-3178C6?style=flat-square&logo=typescript&logoColor=white)](https://www.typescriptlang.org/)
[![PostgreSQL](https://img.shields.io/badge/PostgreSQL-19-4169E1?style=flat-square&logo=postgresql&logoColor=white)](https://www.postgresql.org/)
[![Redis](https://img.shields.io/badge/Redis-8-DC382D?style=flat-square&logo=redis&logoColor=white)](https://redis.io/)

[English](README.md) · **简体中文**

[为什么选择 APICloud](#-为什么选择-apicloud) · [核心特性](#-核心特性) · [系统架构](#-系统架构) · [快速部署](#-快速部署) · [客户端接入](#-客户端接入) · [环境变量](#-环境变量配置) · [本地开发](#-本地开发)

</div>

---

## ✨ 为什么选择 APICloud？

大多数 LLM API 网关试图在一个庞大的单体中塞入几十家模型厂商、充值钱包和分散的运维页面。**APICloud** 反其道而行之：只聚焦 **OpenAI 与 Codex 极致中转性能、账号池风控稳定性与企业团队额度治理**。

| 维度 | APICloud | 传统多厂商中转网关 |
| :--- | :--- | :--- |
| **运行时资源占用** | 单 Rust 二进制 + 内嵌静态前端（Docker 实测稳态 **~6 MiB RSS**） | 150–500+ MiB 内存占用 |
| **热路径延迟** | `bytes::Bytes` 零拷贝 + `memchr` SSE 分帧 + **2–3 RTT Redis Lua** | 多层 JSON 编解码 + 频繁查库 |
| **计费与限额精度** | `10^-8` USD 定点整数微元 + `quota_reset_at` ABA 围栏 | 浮点漂移与高并发扣费竞态 |
| **额度体系** | **无真实资金流**：纯虚拟 USD 团队管控（自然日 `1d` / 自然周 `7d`） | 冗重的充值、钱包与账单流水 |
| **账号池风控保护** | BoringSSL Firefox 指纹池、5h/7d 自动配额暂停线、代理变更防呆锁 | 通用 HTTP 客户端与手工排障 |
| **运维控制台** | 统一 Material 3 浅色 / 纯暗黑界面，一端覆盖成员、只读 TL 与超管 | status / panel / admin 多端割裂 |

---

## 🚀 核心特性

### 1. 纯 OpenAI & Codex 全协议覆盖

| 接口路径 | 核心能力 |
| :--- | :--- |
| `POST /v1/responses` | HTTP SSE 流式、非流式、`/v1/responses/compact`、`/v1/responses/input_tokens`、`/backend-api/codex/responses` |
| `GET /v1/responses` | WebSocket 双向中转：按握手特征隔离 `ctx_pool`、单轮互斥租借、后台 `Ping`/`Pong` 保活、每轮独立准入与结算 |
| `POST /v1/chat/completions` | OAuth 账号自动桥接 Responses SSE/JSON，无缝兼容 OpenAI Chat 协议 |
| `GET /v1/models` 与 `/{model}` | 按分组策略隔离的 Singleflight Codex Manifest 缓存，内建精简目录防污染门禁 |
| `POST /v1/embeddings` · `/v1/images/*` · `/v1/alpha/search` | 原生支持向量嵌入、图像生成/编辑与 Codex Alpha Search |
| `GET /v1/usage` · `/v1/usage/errors` | API Key 自助消耗查询与脱敏错误诊断 |

- **严格客户端准入控制**：网关默认仅放行 **Codex CLI** 与 **OpenAI SDK** 客户端（拒绝浏览器、curl 等非授权客户端），同时提供全局严格模式及单账号级「仅允许 Codex 官方客户端」开关。

### 2. Rust 零拷贝热路径与生产级高可用

- **极致性能数据面**：基于 Axum 0.8 + Tokio + `tikv-jemallocator`，单遍 `bytes::Bytes` 解析、`memchr` 零拷贝 SSE 检查与全局 `BodyMemoryBudget` 内存防 OOM 守卫。
- **无锁四层调度引擎**：
  1. `ArcSwap` 不可变调度快照，热路径零锁读取。
  2. 严格 FIFO 粘性会话单点等待队列（`2s` 短租约心跳防崩溃阻塞 + 断连 RAII 退队）。
  3. Efraimidis–Spirakis 不放回加权随机 Top-K 溢出调度（优先级与负载权重可热调）。
  4. 管理端内置**实时调度概率试算器**，调参前即可预览目标路由池的流量分配比例。
- **全链路风控与自愈**：
  - 统一 `wreq` **BoringSSL Firefox TLS/HTTP2/WebSocket** 指纹池，按 `(account_id, proxy_id, protocol_mode)` 严格隔离并支持 H2 主动 `PING` 探测。
  - **首字暂存（First-Output Staging）**：在首字下发前捕获流内 `server_is_overloaded` 自动软冷却并无感换号；跨号重试自动剥离 `invalid_encrypted_content`。
  - **OAuth Token 主动续期**：基于 Redis 分布式锁支持后台提前 10 分钟续期与 401 按需自动刷新。
  - **全局与单账号配额自动暂停**：支持在「系统设置」配置全局 5h/7d 暂停线，并可在单账号编辑弹窗按需覆盖（`0` = 不暂停，留空 = 继承全局），配额窗口重置后自动恢复调度。

### 3. 无真实资金流的团队管控与三级权限体系

去除所有充值与支付逻辑，专注研发团队内部额度管控。限额窗口严格按业务时区计算（**1d**：自然日 `00:00–23:59`，**7d**：自然周 `周一 00:00–周日 23:59`；`NULL` = 不限，`0` = 零额度禁调）。

| 角色 | 权限范围与控制台视图 |
| :--- | :--- |
| **普通成员（Member）** | 管理员白名单邮箱注册 + SMTP 验证码校验 · 自助加入团队 · 自由创建/吊销多把 API Key（内置 Codex CLI 配置生成器）· 查看渠道可用性脉冲矩阵（`3h` / `12h` / `24h` / `3d`）、个人消耗与脱敏错误日志 |
| **团队 TL（Team Lead）** | 拥有完整普通成员权限，并额外获得**严格只读（仅 `GET`）**团队视角：查看本团队全部成员与额度、全队掩码密钥、全队请求/错误明细及脱敏号池健康 |
| **超级管理员（Admin）** | 全平台治理：团队管理（支持一键同步现有成员额度）、用户调额与清零、路由分组编辑（支持弹窗直接勾选绑定账号）、可分享 3 步 OAuth PKCE 授权接入、代理快捷批量导入与自定义密度预警、全局系统设置与审计日志 |

---

## 🏗 系统架构

```mermaid
flowchart TB
    Client["Codex CLI / OpenAI SDK"] --> Ingress["APICloud 网关 (Axum 0.8 + Tokio)"]

    subgraph Core["Rust 数据面与控制面"]
        Ingress --> Auth["客户端门禁 · L1 Moka 缓存 · BodyMemoryBudget"]
        Auth --> Quota["Redis 8 原子 Lua 准入 (10^-8 USD 整数微元)"]
        Quota --> Sched["四层调度器 (ArcSwap + FIFO 粘性队列 + 加权 Top-K)"]
        Sched --> Pool["wreq BoringSSL Firefox 指纹池 (HTTP/2 + WSS · 账号与代理隔离)"]
        Pool --> Batch["事务微批结算器 (UNNEST + quota_reset_at 围栏)"]
    end

    Pool --> Proxy["静态出口代理池 (HTTP / HTTPS / SOCKS5)"]
    Proxy --> OpenAI["OpenAI / ChatGPT Codex 上游"]

    Quota <--> Redis[("Redis 8\nLua 额度 · 并发槽 · Pub/Sub")]
    Batch --> PG[("PostgreSQL 19\n按月分区表 · 系统配置 · 审计日志")]
    Ingress -.-> UI["内嵌 React 19 + Tailwind v4 控制台\n(Material 3 浅色 / 纯暗黑双主题)"]
```

---

## ⚡ 快速部署

### Docker Compose 一键启动（推荐）

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
```

编辑 `.env`，填写 `POSTGRES_PASSWORD`、`REDIS_PASSWORD`、`JWT_SECRET`、`ENCRYPTION_KEY`、`ADMIN_EMAIL`、`ADMIN_PASSWORD`，然后启动：

```bash
docker compose up -d
```

> **提示**：仓库已配置 GitHub Actions 自动构建并推送预编译 `linux/amd64` 镜像至 `ghcr.io/debug-zhang/apicloud:latest`。

健康检查：

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.1.0"}
```

### 首次初始化步骤

1. 访问 `http://127.0.0.1:8080/login`，使用 `.env` 中设置的初始超管账号登录。
2. **配置邮箱注册白名单**：进入 **系统设置与流量调度**，填写允许自助注册的企业邮箱域名（持久化写入 PostgreSQL，留空时安全拒绝注册）。
3. **添加出口代理与路由分组**：支持多行「快捷添加」代理（如 `socks5://user:pass@host:port`），并创建路由分组。
4. **接入 OpenAI 账号**：进入 **OpenAI 账号池**，点击 **OAuth PKCE 授权接入**，复制授权链接发给账号持有人完成授权并回填回调链接/Code。
5. **创建团队**：进入 **团队管理**，配置入队策略、默认路由池与默认 7d 周额度即可开放成员使用。

---

## 🔌 客户端接入

### Codex CLI（`~/.codex/config.toml`）

```toml
model_provider = "apicloud"
model = "gpt-6.3-astra"

[model_providers.apicloud]
name = "APICloud"
base_url = "https://your-apicloud-domain.example/v1"
env_key = "APICLOUD_API_KEY"
wire_api = "responses"
```

```bash
export APICLOUD_API_KEY="sk-your-generated-key"
codex
```

### OpenAI SDK（Python / Node.js）

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://your-apicloud-domain.example/v1",
    api_key="sk-your-generated-key",
)

resp = client.responses.create(
    model="gpt-6.3-astra",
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
| `BODY_MEMORY_BUDGET_MB` | 否 | `512` | 全局在途请求体内存预算上限 |
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | 是 | — | PostgreSQL 19 数据库连接凭据 |
| `REDIS_PASSWORD` | 是 | — | Redis 8 鉴权密码 |
| `JWT_SECRET` | 是 | — | 64 位十六进制密钥（`openssl rand -hex 32` 生成） |
| `ENCRYPTION_KEY` | 是 | — | 64 位十六进制 AES-256-GCM 密钥（加密账号 Token 与代理密码） |
| `ADMIN_EMAIL` / `ADMIN_PASSWORD` | 是 | — | 首次启动自动初始化的超级管理员账号 |
| `SMTP_HOST` / `SMTP_PORT` / `SMTP_USERNAME` / `SMTP_PASSWORD` / `SMTP_FROM` | 否 | `587` | 用于注册与重置密码验证码发信的 SMTP 配置 |

> **安全说明**：允许注册的企业邮箱域名**绝不**硬编码或存放在 `.env` 中，统一由超级管理员在后台 **系统设置** 中编辑并写入 PostgreSQL。

---

## 📂 目录结构

```text
apicloud/
├── backend/
│   ├── crates/
│   │   ├── apicloud-core/        # 配置、计费定价、客户端门禁、AES/JWT、校验工具
│   │   ├── apicloud-db/          # SQLx PostgreSQL 19 连接池、内嵌迁移、按月分区管理
│   │   ├── apicloud-redis/       # 原子 Lua 限额/并发脚本与 Pub/Sub 集群广播
│   │   ├── apicloud-scheduler/   # ArcSwap 快照、FIFO 粘性队列、加权 Top-K、配额自动暂停
│   │   ├── apicloud-openai/      # wreq BoringSSL Firefox HTTP/WSS 池、SSE 检查器、OAuth PKCE
│   │   └── apicloud-server/      # Axum 0.8 网关、三级 RBAC API、微批落库与全栈 E2E 测试
│   └── migrations/               # 内嵌 SQL 数据库迁移脚本
├── frontend/                     # React 19 + TypeScript 7.1 + Tailwind CSS v4 + Vite + Vitest
├── deploy/                       # BuildKit 多阶段 Dockerfile 与 Docker Compose 部署模板
└── .github/workflows/            # GitHub Actions 自动构建推送 GHCR 镜像
```

---

## 🛠 本地开发

### 环境依赖

- **Rust** `1.101+`（含 `clippy` 与 `rustfmt`）及 BoringSSL / jemalloc 编译链（`cmake`、`clang`、`make`、`perl`）
- **Node.js** `24+` 与 **pnpm** `10+`
- **Docker**（PostgreSQL 19 + Redis 8）

### 常用命令

```bash
# 启动本地 PostgreSQL 19 与 Redis 8
make dev-deps

# 启动 Rust 后端（自动执行迁移）
make dev-backend

# 启动 Vite 前端开发服务
make dev-frontend

# 运行全量检查与测试（clippy、Rust 单元与全栈 E2E、tsc、Vitest、Vite 构建）
make test
```

---

## 🙏 致谢与开源许可

- 架构演进与协议兼容参考了 [sub2api](https://github.com/Wei-Shaw/sub2api) 的生产实践经验。
- 本项目采用 **MIT + NO CLAUDE License（MITNC-1.0）**，详见 [LICENSE](LICENSE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
