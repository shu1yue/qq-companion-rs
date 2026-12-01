# qq-companion-rs 技术架构说明

本文档面向希望深入理解、调优或二次开发 `qq-companion-rs` 的开发者，系统说明核心模块划分、4 层 KV Prefix Cache 布局、System 1 / System 2 协同、3 层无损记忆与社交图谱、以及安全与并发边界。

---

## 1. 模块布局（`src/`）

项目遵循严格的单文件 `<= 600` 行生产代码与单函数 `<= 160` 行门禁（见 `scripts/check_arch.sh`），按职责拆分为清晰子模块：

```text
src/
├── main.rs / lib.rs        # 进程入口、Axum 路由（/onebot/v11/ws, /healthz）与优雅退出
├── config/                 # 强校验环境配置解析（env_parse.rs / validate.rs）
├── ws.rs                   # OneBot 11 反向 WS 接入、Token 鉴权与请求/回执分发
├── normalizer/             # CQ 码与 JSON 消息段归一化、合并转发展开、别名词边界识别
├── jev/                    # System 1 0-Token 决策客户端（Google Decisions 优先 + SystemOne 降级）
├── buffer/                 # 分块 Append-Only 群/私聊热窗、图片/视频/语音媒体索引与多图回溯
├── store/                  # SQLite WAL 状态库：热窗持久化、阶段胶囊、档案/笔记、关系图谱、体力槽、配额账本
├── vcp/                    # System 2 OpenAI 兼容主对话引擎、4 层缓存拼装、工具循环与后台记忆提炼
├── service/                # 核心编排管线：入站防抖 -> 读空气门禁 -> 上下文拼装 -> 回复与后处理
│   ├── ingress*.rs         # 入站防抖合并、媒体/语音预登记、引用消息回溯
│   ├── air_gate.rs         # System 1 读空气、昼夜预算软停机、体力槽与同行 Bot 避让
│   ├── reply_stage.rs      # 主脑推理、并发保护、超时软提示与分段发送
│   ├── memory_worker.rs    # 异步批量长期记忆与关系图谱提炼（增量更新 + 护栏落盘）
│   ├── episode_worker.rs   # 热窗整块溢出阶段胶囊折叠（防抖与碎片合并）
│   ├── deep_distill.rs     # 旗舰模型离线溯源深度重炼（/deep_distill）
│   ├── memory_guard.rs     # 跨实体归属防串台校验（外号互斥、正文冒认清洗、模板抄袭拦截）
│   └── owner_cmd.rs        # OWNER_QQ 专属命令（/sleep, /wake, /status, /stats, /graph, /deep_distill）
├── formatter/              # 反八股过滤、书面破折号自然化、分段拆句、长文合并转发折叠
├── web_search/             # Serper + AnySearch + Tavily 搜证与 SSRF 安全网页抓取
├── video/                  # B 站/QQ 短视频解析、Omni 视觉/音频听辨与临时上传管理
├── media.rs / tts.rs       # 图片像素上限压缩与 DashScope TTS 语音合成
└── net/                    # 统一 SafeHttpClient（DNS 校验、内网 IP 封禁、响应体硬上限）
```

---

## 2. 4 层 KV Prefix Cache 分层拼装

为了在长上下文群聊里维持高 Prefix Cache 命中率，系统严格将 Prompt 按“变化频率从低到高”分层排布（且严禁在高层注入动态时间戳）：

1. **Layer 0（跨群全局静态底座）**：角色设定（`prompts/*_persona.md`）、群发言规范（`prompts/group_speaking_rules.md`）及工具使用约束。所有群共享完全一致的字节前缀。
2. **Layer 1（分群低频冻结层，1a/1b 解耦刷新）**：
   - `Layer 1a`：长期人物档案摘要 + 核心群梗（普通后台提炼后延后到空闲 `>= 1200s`（隐式）或 `3500s`（显式 1h）再合并刷新，绝不被热窗裁切顺带击穿）；
   - `Layer 1b`：活跃期分块 Append-Only 阶段记忆胶囊（默认 `EPISODE_MIN_KEEP=12`）与可选 Bot 历史自述（默认关闭防口癖自我强化）。
3. **Layer 2（分块 Append-Only 对话热窗）**：
   - 群聊默认 `GROUP_WINDOW_MIN=30` → `GROUP_WINDOW_MAX=120`，私聊默认 `16` → `28`；
   - 窗口未满前**只做尾部追加，绝不逐条弹出头部**，确保连续数十轮共享同一前缀；
   - 到达上限时一次性整块裁去最老部分并异步折叠成 1 条阶段记忆胶囊压入 Layer 1b。
4. **Layer 3（当前轮动态注入尾段）**：当前时间、发言人卡片、1 跳/2 跳 Ego Graph 关系提示、关键词命中笔记与待查看媒体标签（`#M1`、`#I1` 等）。

支持三种缓存模式（`CACHE_MODE`）：
- `implicit`（默认）：依赖上游自动前缀缓存，0 额外写费，适合绝大多数 OpenAI / DashScope 兼容上游；
- `explicit` / `explicit_1h`：为支持显式 `cache_control` 锚点的上游注入精细缓存边界。

---

## 3. System 1 读空气与昼夜节奏控制

群聊非显式触发（未 `@Bot`、未引用、未叫名）时，消息会先进入轻量的 System 1 门禁链路：

1. **前置零开销过滤**：拦截拉黑 Bot、同行 Bot 避让窗、群浅睡/深睡、以及**昼夜分段随机预算软闸门**（若配置 `GROUP_RANDOM_SOFT_STOP_CALLS=N`，本地时间 `< 14:00` 释放 `45%`、`< 19:00` 释放 `75%`、`>= 19:00` 释放 `100%`，防止白天就把全天主动插话额度花光；显式 `@` / 引用 / 叫名始终畅通）。
2. **4 维决策模型评估**：经由 `jev` 并发评估：
   - `talking_to_bot`：是否在隔空跟 Bot 说话（动态注入群内同行 Bot 名单防止抢答）；
   - `private_peer_chat`：是否是群友间的纯私密/点对点对话（高置信度一票否决）；
   - `closing_ack`：是否是“好的/谢谢/嗯嗯”这类礼貌收尾；
   - `open_hook`：是否有自然好接的话茬或梗。
3. **体力槽与动态浅睡**：连续主动冒泡触发过热或体力耗尽时自动进入动态浅睡回蓝（普通群友 `@` 依然秒醒），避免刷屏打扰群友。

---

## 4. 三层无损记忆漏斗与三维关系图谱

- **Tier 1（热窗）**：最近数十条原汁原味的群/私聊消息，进程重启时自动从 SQLite 恢复。
- **Tier 2（阶段记忆胶囊 Episodes）**：每次热窗整块裁剪时，后台使用低价高速模型将溢出段落压缩为 1 条带时间范围与关键词的事件胶囊；近期胶囊常驻 Layer 1b，历史胶囊归档后支持按需检索。
- **Tier 3（长期档案 Profiles + 专题笔记 Notes + 关系图谱 Relations）**：
  - 定期对新增对话做后台异步提炼，并由 `memory_guard.rs` 拦截 PII（手机号/邮箱）、运维调试黑话、以及把同行 Bot/他人的言行错归到错误 QQ 上的跨实体串台；
  - 关系图谱用 `strength / warmth / dominance` 三轴配合 4 类社会契约存储，经时间半衰期衰减后以自然语言形式渲染给主脑，**绝不向主脑暴露冰冷浮点分**。

---

## 5. 按需 4 工具多模态感官

主对话模型通过标准 Function Calling 按需触发 4 个内置工具（单轮有最大步数与超时保护）：

1. **`web_search`**：并发/降级调用 Serper（Google）、AnySearch 与 Tavily，支持时效性新闻、事实核查与新梗检索；
2. **`read_webpage`**：基于 `SafeHttpClient` 抓取允许名单内的指定 URL 正文并清洗提取结构化文本，支持直接阅读群聊近期共享链接；
3. **`inspect_media`**：按引用编号 `#M1` 或 B 站 BV 号按需查看 B 站/QQ 短视频，或通过 OneBot `get_record(mp3)` 拉取 QQ 原生语音条送入 Omni 音频模型识别歌词、旋律、语气与内容；
4. **`reverse_image_search`**：对本轮附图调用视觉反搜（Serper Lens），识别梗图出处、动画/游戏角色或原图来源。

---

## 6. 安全与运维边界

- **SSRF 防护（`src/net/`）**：所有外网请求统一走 `SafeHttpClient`，解析目标主机 DNS 后拒绝环回/内网/链路本地/元数据网段，禁止重定向逃逸，并对响应体施加严格字节上限。
- **鉴权与隔离**：OneBot WS 强制校验 `ONEBOT_TOKEN`（拒绝空值或示例占位符）；私聊默认仅响应 `OWNER_QQ`；私聊与群聊使用完全独立的 `scope` 与账本配额。
- **数据持久化**：所有运行状态集中保存在 `DATA_DIR` 下的单文件 SQLite（WAL 模式），备份和迁移只需拷贝 `data/` 与 `prompts/` 目录。
