# qq-companion-rs

[![CI](https://github.com/shu1yue/qq-companion-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/shu1yue/qq-companion-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/shu1yue/qq-companion-rs)](https://github.com/shu1yue/qq-companion-rs/releases)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)
[![OneBot 11](https://img.shields.io/badge/Protocol-OneBot%2011-green)](https://github.com/botuniverse/onebot-11)

**一个面向真实活人 QQ 群与私聊的高拟真、低成本、单二进制 Rust AI 伴侣引擎。**

它不是又一个“关键词触发 + 聊天记录全量塞 Prompt”的通用框架，而是为了把 **旗舰大模型的群聊质感**、**真实社交边界感（读空气）**、**长期无损记忆与群友关系图谱** 以及 **极致的 KV Cache 与服务器资源效率** 揉进一个零运行时依赖的 Rust 单二进制里。

---

## ✨ 关于本项目与 Vibe Coding

坦诚说明：**本项目是一个由非程序员产品发起人，通过深度 Vibe Coding（AI 结对工程）主导架构演进、拆解需求、真实群聊长期 Dogfooding 与持续迭代打磨出来的开源项目。**

但“AI 辅助编写”绝不等于“能跑就行的草台代码”。为了让一个 AI 深度参与的 Rust 工程保持长期可维护与生产级稳定，本项目从早期就设立了极其严格的自动化工程门禁：

- **硬性架构红线门禁（[`scripts/check_arch.sh`](scripts/check_arch.sh)）**：CI 强制校验 76 个 Rust 模块单文件生产代码 `<= 600` 行、单函数 `<= 160` 行；禁止裸 `reqwest::Client`（统一经由带 SSRF 防护与响应体上限的 `SafeHttpClient`）；禁止无界 `.text()/.bytes()`、禁止 `todo!()` 与 `.lock().unwrap()`。
- **零警告静态检查与 128 项全链路回归测试**：`cargo clippy --all-targets -- -D warnings` 零警告；`tests/` 下 12,000+ 行 Mock 端到端集成测试覆盖 OneBot 协议、KV Prefix Cache 冻结边界、读空气概率门禁、并发防抢麦、记忆串台防护与离线深度重炼、视频/语音多模态工具与故障降级。
- **真实 2C2G 小主机生产实测数据**：
  - 全天高活跃实测常驻内存峰值 **~89 MB**（`0 B` Swap），单二进制轻量部署；
  - 旗舰大模型长群聊上下文 **KV Prefix Cache 命中率 56%+（单轮 62%+，连聊 75%～89%）**；
  - 在 20+ 人活跃技术/游戏群全天自然互动（~75 次旗舰主脑调用 + 记忆提炼 + 视频/图像多模态理解）下，真实 API 日消耗约 **¥5.7～¥6.7 / 天**。

如果你也对“产品直觉 + 严格工程门禁 + AI 编程”能做到什么程度感到好奇，欢迎直接翻看 `src/` 和 `tests/`！

---

## 🧠 核心特性

| 维度 | 核心设计 | 解决什么真实痛点 |
|---|---|---|
| **4 层 KV Cache 金字塔** | `Layer 0` 跨群共享静态底座 → `Layer 1` 分群长期档案/热记忆胶囊 → `Layer 2` 分块 Append-Only 热窗 → `Layer 3` 当前轮次动态召回与关系图谱 | 拒绝每来一条消息就滑窗失效重算全量 Prefill；单轮长上下文直省近半 Token 费用 |
| **System 1 读空气门禁** | 0 输出 Token 决策模型（支持 Google `gemini-decision-1` 优先 + 阿里云百炼 `SystemOne` 自动降级）并行评估 4 维信号：`talking_to_bot` / `private_peer_chat` / `closing_ack` / `open_hook` | 群友互相唠嗑、喊同行 Bot、礼貌收尾时不尴尬抢话；有真正好玩的话题才顺势接梗 |
| **3 层无损记忆漏斗** | 原始消息热窗满额整块裁剪 → 自动折叠为 **阶段记忆胶囊（Episode）** → 后台提炼 **长期人物档案（Profile）** 与 **可检索笔记（Note）**；内置跨实体归属防串台校验 | 兼顾长时记忆与瘦身上下文，避免“记忆越攒越贵”和“把群友 A 的事张冠李戴到群友 B 头上” |
| **三维动态社交关系图谱** | 持续追踪 `亲密度 × 温度 × 主导权` + 四类社会契约（共同分享 / 权威排序 / 平等匹配 / 市场定价），含时间半衰期与 1 跳 / 2 跳 Ego Graph 渲染；支持 `/graph` 查看群关系报告 | 让 Bot 分得清谁和谁是铁哥们、谁爱互怼、谁偏严肃，不再对所有群友用同一个“客服微笑” |
| **4 工具按需多模态感官** | 主脑按需调用 `web_search`（Serper / AnySearch + Tavily 降级）、`read_webpage`（SSRF 防护 + 网页精读）、`inspect_media`（B 站与 QQ 短视频 / **QQ 原生语音唱歌听辨**）、`reverse_image_search`（以图搜图溯源） | 默认不盲目拉图拉视频烧钱，需要核实时主脑自己“看片、听歌、以图溯源、读网页、查谷歌” |
| **拟人节奏与群控防护** | 体力槽动态浅睡 + **昼夜平滑随机预算释放（45% / 75% / 100%）** + 防抖合并连发 + 同行 Bot 单轮防循环接梗 + 反八股/书面破折号清洗 + 长文自动合并转发折叠 | 白天不透支晚间活跃度，不被群友连发刷屏拆碎语境，不会和群里其他 AI 无限互回死循环 |
| **零依赖轻量架构** | 纯 Rust (`tokio` + `axum` + `rusqlite` bundled SQLite WAL)，无外部数据库、无 Redis、无 Python/Node 依赖 | 1C1G / 2C2G 低配 VPS 轻松常驻，重启自动热恢复近期群上下文 |

---

## 🏗️ 系统架构总览

```mermaid
flowchart LR
    OB["OneBot 11 Client<br/>(NapCat 等反向 WS)"] <-->|"/onebot/v11/ws<br/>Token 鉴权"| NORM["事件归一化 & 防抖合并<br/>normalizer / service"]
    NORM --> GATE["System 1 读空气 & 路由门禁<br/>Jev (Gemini Decisions / SystemOne)<br/>体力槽 · 昼夜预算 · 同行避让"]
    GATE -->|静默观察| MEM["SQLite WAL 状态库<br/>热窗 · 阶段胶囊 · 档案 · 关系图谱"]
    GATE -->|触发回复| CTX["4 层 KV Prefix Cache 拼装<br/>L0 静态底座 → L1 档案/胶囊<br/>→ L2 分块热窗 → L3 动态召回"]
    MEM <--> CTX
    CTX --> LLM["System 2 主对话引擎<br/>OpenAI 兼容 API (Qwen / GPT 等)"]
    LLM <-->|Function Calling| TOOLS["4 感官工具<br/>web_search · read_webpage<br/>inspect_media (视频/语音) · reverse_image_search"]
    LLM --> FMT["自然化输出清洗<br/>反八股 · 分段节拍 · 长文折叠 · TTS"]
    FMT --> OB
```

更深入的模块拆分、SQLite 表结构、缓存锚点布局与安全边界，请阅读 [**ARCHITECTURE.md**](ARCHITECTURE.md)。

---

## 🚀 5 分钟快速上手

本项目采用 **标准 OneBot 11 反向 WebSocket** 协议，可与任何兼容 OneBot 11 的客户端（如 NapCat）配合运行。

### 方式一：下载预编译二进制（推荐，Linux x86_64）

前往 [Releases](https://github.com/shu1yue/qq-companion-rs/releases) 下载最新的 `qq-companion-rs-v*-linux-x86_64.tar.gz`：

```bash
tar -xzf qq-companion-rs-v1.0.0-linux-x86_64.tar.gz
cd qq-companion-rs-v1.0.0-linux-x86_64
cp .env.example .env
# 编辑 .env，填入最小必填项（见下文）
./qq-companion-rs
```

### 方式二：Docker Compose 部署

```bash
git clone https://github.com/shu1yue/qq-companion-rs.git
cd qq-companion-rs
cp .env.example .env
# 编辑 .env 并按需修改 prompts/ 下的角色模板
docker compose up -d --build
```

### 方式三：源码编译（Rust 1.80+）

```bash
git clone https://github.com/shu1yue/qq-companion-rs.git
cd qq-companion-rs
cp .env.example .env
cargo run --release
```

---

## ⚙️ 最小配置 vs 全能配置

### 1. 极速体验（仅需 1 个 OpenAI 兼容 API Key）

在 `.env` 中仅填写以下必填项即可启动全部核心群聊、私聊、记忆与关系图谱能力（其余可选能力自动平滑降级）：

```dotenv
ONEBOT_TOKEN=replace-with-a-random-secret-at-least-8-chars
BOT_QQ=100000001
OWNER_QQ=100000002
BOT_ALIASES=小星,星澜
ALLOWED_GROUP_IDS=200000001

VCP_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1
VCP_API_KEY=sk-your-api-key
VCP_PRIVATE_AGENT=qwen4-max
VCP_GROUP_AGENT=qwen4-max
VCP_GROUP_CASUAL_AGENT=qwen4-max
VCP_VISION_AGENT=qwen3.7-flash
```

然后在你的 OneBot 11 客户端（如 NapCat）中配置一条 **反向 WebSocket** 指向：
- URL：`ws://127.0.0.1:8080/onebot/v11/ws`（如与 Docker 同机通信请改为宿主机或容器网段地址）
- Access Token：与 `.env` 中 `ONEBOT_TOKEN` 完全一致

启动后可访问健康检查端点确认状态：

```bash
curl -fsS http://127.0.0.1:8080/healthz
```

### 2. 进阶全能模式（按需开启）

- **System 1 读空气 & 多模态门禁**：配置 `JEV_GOOGLE_ENDPOINT`（仓库自带 [`gemini-proxy/`](gemini-proxy/README.md) 可一键部署至 Vercel 东京节点）和/或 `JEV_API_KEY`（阿里云百炼 SystemOne）。
- **真联网搜证**：配置 `SERPER_API_KEY` 和/或 `TAVILY_API_KEY`。
- **看视频 & 听原声语音唱歌**：开启 `ENABLE_VIDEO=true`，配置支持多模态的 `VCP_OMNI_AGENT`（如 `qwen3.8-omni-flash`）与 `DASHSCOPE_UPLOADS_ENDPOINT`。
- **拟真语音回复（TTS）**：开启 `ENABLE_TTS=true` 并配置 `TTS_MODEL` 与 `TTS_VOICE_ID`。
- **自定义人设**：直接修改 [`prompts/group_persona.md`](prompts/group_persona.md)、[`prompts/private_persona.md`](prompts/private_persona.md)、[`prompts/group_speaking_rules.md`](prompts/group_speaking_rules.md)，系统按文件 `mtime` **自动热加载**，无需重启。

---

## 🛠️ 管理员（OWNER_QQ）内置命令

仅 `OWNER_QQ` 可执行（群聊中需 `@Bot` 或直接发斜杠命令；私聊中可带目标群号远程操控）：

| 命令 | 说明 | 示例 |
|---|---|---|
| `/sleep [群号] [时长]` | 让指定群或全部群进入深睡静音（期间 0 模型调用，仍记录群上下文） | `/sleep 2h`、`/sleep 70001 30m`、`@小星 先睡会儿` |
| `/wake [群号]` | 立即唤醒深睡/浅睡中的群聊 | `/wake`、`@小星 醒醒` |
| `/status [群号]` | 查看运行状态、剩余体力槽、浅睡/深睡倒计时与热窗水位 | `/status` |
| `/stats [群号]` | 查看当日调用量、KV Cache 命中率、工具耗时与预算消耗统计 | `/stats` |
| `/graph [群号]` | 查看纯人类互动排行、双向乒乓好友对与 Bot 关系图谱快照 | `/graph 70001`、`看图谱` |

---

## 🧪 本地开发与质量门禁

提交 PR 或二次开发前，请确保以下三道门禁全部通过（与 GitHub Actions CI 完全一致）：

```bash
# 1. 架构红线检查（文件/函数长度、禁用裸 HTTP 客户端、禁用锁 panic 等）
bash scripts/check_arch.sh

# 2. 零警告 Clippy 静态审查
cargo clippy --all-targets -- -D warnings

# 3. 全量单元测试 + 110 项端到端回归测试
cargo test -- --test-threads=4
```

---

## ⚠️ 合规与免责声明

- 本项目是一个**协议中立的 OneBot 11 服务端引擎与 AI 编排程序**，不包含任何第三方 IM 客户端的逆向代码、抓包脚本或绕过风控逻辑。
- 请严格遵守所在平台的服务条款与当地法律法规，仅在已获授权的个人测试群或亲友群内合理使用；请勿用于群发骚扰、垃圾广告或任何违规用途。
- 请务必妥善保管 `.env` 中的所有 API Key 与 `ONEBOT_TOKEN`，切勿将真实密钥或包含真实聊天记录的 `data/` 目录上传至公开仓库。

---

## 📄 开源协议

本项目基于 [**GNU Affero General Public License v3.0 (AGPL-3.0)**](LICENSE) 协议开源。

- 个人开发者、极客与社区爱好者可自由学习、自托管、修改和二次创作；
- 若你将修改后的版本作为网络服务对外提供（SaaS / 商业化云端托管等），请依据 AGPL-3.0 协议向用户公开对应修改后的完整源代码。
