# APICloud

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.101%2B-orange.svg)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-7.1%2B-3178C6.svg)](https://www.typescriptlang.org/)

[English](README.md) | [简体中文](README_CN.md)

**APICloud** 是基于 **Rust** 与 **TypeScript**、配合最新稳定版 **PostgreSQL** 与 **Redis** Clean-room 重构的新一代 **纯 OpenAI 高性能 API 中转与团队额度管控平台**。

---

## 核心特性

- **纯 OpenAI & Codex 全协议覆盖**
  - `POST /v1/responses`（HTTP SSE 流式、非流式、`/v1/responses/compact`、`/v1/responses/input_tokens`、`/backend-api/codex/responses`）
  - `GET /v1/responses`（WebSocket 双向中转：按握手特征隔离 `ctx_pool`、单轮互斥租借、后台 `Ping`/`Pong` 保活、每轮 `response.create` 独立准入与结算）
  - `POST /v1/chat/completions`（OAuth 账号自动桥接 Responses API，API Key 账号原生透传）
  - `GET /v1/models` 与 `GET /v1/models/{model}`（内建按分组策略隔离的 Singleflight Codex Manifest 缓存与精简目录防污染门禁）
  - `POST /v1/embeddings`、`POST /v1/images/generations`、`POST /v1/images/edits`、`POST /v1/alpha/search`
  - **严格客户端准入控制（对齐 `sub2api`）**：网关默认仅允许 **Codex CLI** 与 **OpenAI SDK** 客户端访问（拒绝 Claude Code、浏览器及其他非授权客户端），并为 OpenAI OAuth 账号提供「仅允许 Codex 官方客户端」独立开关
  - `GET /v1/usage`、`GET /v1/usage/errors`、`GET /v1/sub2api/billing`（API Key 自助用量与脱敏错误查询）
- **极致性能（Rust 零拷贝热路径）**
  - 单遍 `bytes::Bytes` 解析、`memchr` 零拷贝 SSE 分帧与 `tikv-jemallocator`（稳态 RSS < 50 MB）
  - **2–3 RTT Redis 热路径**：原子 Lua 脚本使用 `10^-8` USD 整数微元避免浮点漂移与 Lua 5.1 科学计数法隐患，结合 `CACHE_MISS` 微批排空屏障确保零丢账
  - 无锁 `ArcSwap` 调度快照、按 `(account_id, proxy_id, protocol_mode)` 严格隔离的 HTTP/2 连接池（含主动 `PING` 探测与 H2→H1 自动降级）、PostgreSQL `UNNEST` 事务微批落库
  - 发往 `chatgpt.com` 与 `auth.openai.com` 的全部 OAuth HTTP/WSS 流量统一使用 `wreq` BoringSSL Firefox 指纹池
- **面向真实生产运维的稳定性设计**
  - 两阶段调度：粘性命中先进入严格 FIFO 单点等待队列（带 `2s` 短租约心跳防崩溃阻塞与断连 RAII 退队），队列满或触发 Sticky Escape 后再按 Efraimidis–Spirakis 不放回加权洗牌溢出至 Top-K
  - 首字暂存（First-Output Staging）感知流内 `server_is_overloaded` 自动软冷却并无感换号，支持跨号 `invalid_encrypted_content` 自动剥离重试
  - 一等公民 8 级账号运行时状态（含实时 `配额暂停`）、订阅到期自动同步剔除、`proxy_id` 变更二次安全锁
- **无真实资金流的团队额度管控 + Google 美学统一控制台**
  - **无钱包/支付冗余**：虚拟 USD 限额窗口（`1d` 自然日 00:00–23:59 / `7d` 自然周 周一 00:00–周日 23:59 / `total`），严格遵循 `NULL` = 不限、`0` = 零额度禁调
  - **管理员专属数据库邮箱域名白名单**：强制开启、绝不硬编码、不写 `.env`，配合严格 ASCII 格式与永久单邮箱唯一约束、SMTP 验证码及 IP 限频
  - **单一前端覆盖三级角色（Material 3 / Google Cloud Light & True Dark 双主题）**：
    - **普通用户**：邮箱自注册选团队、自由创建多把 API Key（内置 Codex CLI `env_key` 安全配置生成器）、查看渠道可用性脉冲矩阵与个人用量/脱敏错误日志
    - **团队 TL（严格只读）**：在普通用户权限之上，新增只读团队控制台（全队成员与限额、全队掩码密钥、全队请求/错误明细与脱敏号池健康）
    - **超级管理员**：全平台治理、实时调度概率模拟器、一键原子重置额度、账号/代理/团队/注册域名策略管理与审计日志

---

## 快速部署（Docker Compose）

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
# 编辑 .env：填写 POSTGRES_PASSWORD、REDIS_PASSWORD、JWT_SECRET、ENCRYPTION_KEY、ADMIN_EMAIL、ADMIN_PASSWORD
docker compose up -d
```

健康检查：

```bash
curl -fsS http://127.0.0.1:8080/health
```

随后打开 `http://127.0.0.1:8080/login` 登录超管账号，在 **系统与调度配置 → 邮箱注册策略** 中配置允许注册的邮箱域名，创建路由分组与团队并接入 OpenAI 账号即可使用。

---

## 本地开发

### 依赖要求

- **Rust** 最新稳定版（`1.101+`，含 `clippy` 与 `rustfmt`）
- **Node.js** `24+` 与 **pnpm** `10+`（TypeScript `7.1+`）
- **Docker**（PostgreSQL + Redis）
- BoringSSL / jemalloc 编译链（`cmake`、`clang`、`make`、`perl`）

### 启动命令

```bash
# 启动本地 PostgreSQL 与 Redis
make dev-deps

# 启动 Rust 后端
make dev-backend

# 启动 TypeScript 前端
make dev-frontend

# 运行全量检查与测试
make test
```

---

## 开源许可

本项目采用 **MIT + NO CLAUDE License（MITNC-1.0）**，详见 [LICENSE](LICENSE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
