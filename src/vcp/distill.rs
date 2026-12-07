use super::protocol::{extract_api_usage, ChatCompletionRequest, ChatMessage};
use super::{is_dashscope_backend, VcpClient, VcpError};
use crate::models::{Scene, VcpUsage};
use crate::util::{local_fixed_offset, truncate_chars};
use chrono::Utc;
use serde::Deserialize;
use std::time::Duration;
use tracing::warn;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DistilledProfile {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub aliases: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DistilledNote {
    #[serde(default)]
    pub topic_key: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub keywords: String,
    #[serde(default = "default_importance")]
    pub importance: i64,
}

fn default_importance() -> i64 {
    3
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DistilledRelation {
    #[serde(default)]
    pub from_id: String,
    #[serde(default)]
    pub to_id: String,
    #[serde(default = "default_rel_strength")]
    pub strength: f64,
    #[serde(default = "default_rel_warmth")]
    pub warmth: f64,
    #[serde(default)]
    pub dominance: f64,
    #[serde(default)]
    pub contract: String,
    #[serde(default)]
    pub note: String,
}

fn default_rel_strength() -> f64 {
    0.40
}

fn default_rel_warmth() -> f64 {
    0.25
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DistilledMemoryBatch {
    #[serde(default)]
    pub profiles: Vec<DistilledProfile>,
    #[serde(default)]
    pub notes: Vec<DistilledNote>,
    #[serde(default)]
    pub relations: Vec<DistilledRelation>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct FoldedEpisode {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub keywords: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct FoldedEpisodeBatch {
    #[serde(default)]
    pub episode: Option<FoldedEpisode>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DeepRedistillBatch {
    #[serde(default)]
    pub profiles: Vec<DistilledProfile>,
    #[serde(default)]
    pub notes: Vec<DistilledNote>,
    #[serde(default)]
    pub delete_note_keys: Vec<String>,
}

impl VcpClient {
    fn resolve_distill_endpoint(
        &self,
        scene: Scene,
        for_episode_fold: bool,
    ) -> (&str, &str, String) {
        let (base_url, api_key, fallback_model) = match scene {
            Scene::Private => (
                self.cfg.vcp_private_base_url.as_str(),
                self.cfg.vcp_private_api_key.as_str(),
                self.cfg.vcp_private_agent.as_str(),
            ),
            Scene::Group => (
                self.cfg.vcp_group_base_url.as_str(),
                self.cfg.vcp_group_api_key.as_str(),
                self.cfg.vcp_group_agent.as_str(),
            ),
        };
        let distill_model = resolve_distill_model_name(
            &self.cfg.memory_distill_model,
            base_url,
            fallback_model,
            for_episode_fold,
        );
        (base_url, api_key, distill_model)
    }

    /// 后台长期记忆提炼：解析失败必须返回 `Err(VcpError::ParseFailed)`，绝不把畸形输出伪装成空批次导致水位线白白前推。
    pub async fn distill_memories(
        &self,
        scene: Scene,
        scope: &str,
        existing_profiles_summary: &str,
        transcript: &str,
        explicit: bool,
    ) -> Result<(DistilledMemoryBatch, VcpUsage), VcpError> {
        let (base_url, api_key, distill_model) = self.resolve_distill_endpoint(scene, false);
        let is_ds = is_dashscope_backend(base_url, &distill_model);

        let today_date = Utc::now()
            .with_timezone(&local_fixed_offset(self.cfg.timezone_offset_hours))
            .format("%Y-%m-%d")
            .to_string();
        let bot_name = self.cfg.bot_primary_name();
        let mut forbidden_bot_qqs: Vec<&str> = self
            .cfg
            .peer_bot_qq
            .iter()
            .chain(self.cfg.blocked_bot_qq.iter())
            .map(String::as_str)
            .chain(std::iter::once(self.cfg.bot_qq.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        forbidden_bot_qqs.sort_unstable();
        forbidden_bot_qqs.dedup();
        let forbidden_bot_qq_clause = if forbidden_bot_qqs.is_empty() {
            String::new()
        } else {
            format!("（严禁建档 QQ 名单：{}）", forbidden_bot_qqs.join("、"))
        };
        let sys = format!(
            "你是严谨的长期记忆整理助手（当前本地日期：{today_date}；涉及今年/明年/具体年份表述必须以此日期为准，严禁惯性写成过时年份）。请从下面的聊天记录中，**只提取明确、高置信度、具有长期参考价值的事实**，绝不脑补、绝不记录一次性闲聊废话。\n\
请严格只输出一个合法 JSON 对象（不要任何解释文字）：\n\
{{\n\
  \"profiles\": [\n\
    {{\"user_id\": \"纯数字QQ号\", \"display_name\": \"当前群昵称\", \"aliases\": \"外号1、外号2\", \"summary\": \"合并旧档案后的极精炼长期背景(160字内，涵盖作息/偏好/常用设备/常玩游戏/习惯等明确事实，并在末尾附极短一句相处印象如：相处印象：爱互怼的嘴硬损友/聊得来的熟人)\"}}\n\
  ],\n\
  \"notes\": [\n\
    {{\"topic_key\": \"简短稳定主题键(<=12字,最多1个冒号,如: 阿明作息 / 群梗:摸鱼 / 称呼:老林)\", \"content\": \"一句话清晰事实或黑话释义\", \"keywords\": \"关键词1,变体词2,关键词3\", \"importance\": 4}}\n\
  ],\n\
  \"relations\": [\n\
    {{\"from_id\": \"纯数字QQ号或BOT(仅代表{bot_name}自己)\", \"to_id\": \"对方纯数字QQ号\", \"strength\": 0.60, \"warmth\": 0.35, \"dominance\": 0.0, \"contract\": \"共同分享|权威排序|平等匹配|市场定价\", \"note\": \"一句话社交默契或互动近况(35字内)\"}}\n\
  ]\n\
}}\n\
规则：\n\
1. 若没有值得长期记住的新事实，直接返回 {{\"profiles\":[],\"notes\":[],\"relations\":[]}}；\n\
2. 人物档案中 `aliases` 只填群友明确互称的本人稳定外号（如 阿明、老林），必须严格核对 `(QQ:纯数字)` 本人自称或他人明确点名，**严禁把甲的外号/经历/生活细节短句/简介模板串写复制到乙的档案里，也严禁在 `summary` 正文里替乙认领甲的外号，严禁把群内同行 AI 的外号、普通物品/周边/食物名词（如 冰箱、冰箱贴、手办、壁纸）、一次性起哄外号或泛称（如 好姐妹、群友）写进人类群友的 `aliases`**；**`summary` 只沉淀跨天稳定的长期底色（性格、常玩游戏、常用设备、作息、职业/偏好等），严禁写“本次聊天中/今天刚刚/某日请假休息”这类一次性单日流水账，严禁写与同行 AI 的请教/互怼互动，严格区分计划/未来日程与已发生事实（例如“计划下周飞抵”绝不得写成“已飞抵/已完成”）；已落地的短期行程或过期计划须同步转为极简过去背景或直接清理，严禁保留“计划X月X日飞抵/当日/今天/明天”等过时未来态与相对时间词，多周恢复期或阶段安排必须锚定绝对起算年月（如“2026年12月上旬受伤，休整约两周”），严禁留无锚点的“后续两周/接下来几天”；压缩合并句子时严禁把两件不同方式/对象硬拼歪曲语义（例如不得把“火车车况差”与“自驾燃油费高”压成“列车燃油成本高”）；同场多人接龙聊同一话题（如车险、维修、购物）时，只沉淀每位发言人本人明确自述的事实，严禁把旁人的吐槽经历揉进仅随口附和者的档案**；若群友只是复制粘贴了其他 AI 的记忆日志/截图文本，严禁把日志里的动作安到粘贴者本人头上；若本批聊天明确纠正了旧档案或旧笔记里的错误/过时事实，必须同步删改对应 `profile` 与旧 `topic_key` 的 `note`；明显夸张玩梗数字须注明“玩梗自嘲”而非当真；\n\
3. **重点沉淀群内黑话与科普过的暗梗**：若聊天中反复出现特定群梗/谐音称呼或有群友专门科普解释了某个暗梗，务必提炼进 `notes`（`topic_key` 必须简短紧凑、不超过 12 字且最多含 1 个冒号，如 `群梗:<词>` / `黑话:<词>` / `称呼:<词>`，严禁双冒号长标题；若已有目录中存在同一话题则严格复用原 `topic_key`，**严禁拆出 `<原键>细节` / `<原键>补充` 等同义分裂键**，`keywords` 写齐原词与常见谐音变体）。**严格分类与核实**：`称呼:<词>` 仅限明确指向某位具体群友的稳定外号（严禁把反问句、一次性起哄词、同行 AI 衍生封号如“XX大王”、物品名词或通用网络流行语标成 `称呼:`）；`健康:<词>` 仅限人类群友真实身心健康，严禁用于软件/渠道/额度异常；**严禁新建 `AI创作:`、`AI行为:`、`AI生日:`、`AI口癖:` 等以同行 AI 为主角的笔记，也严禁在笔记正文中把「{bot_name}/自己」归入“群友”**；**严禁对音译昵称、未知缩写或圈内黑话望文生义猜测对应平台/游戏全称（未在本批聊天明确出现全称绝不自行猜成某平台或其他作品）、原作出处、角色名、英文副标题或虚假词源，不确定出处时只描述群内实际用法**；**同行 AI 的零散戏称统一合并进对应汇总词条，不要每出现一个新戏称就另建单条笔记，也不要把同行 AI 随口整理的攻略、科普、歌词创作、误推撤回或一次性知识点（含单次二手物品估价、通用导购比价问答）写成长期笔记**；严禁漏拼/错拼人名缩写，严禁把转发/路人事迹与群友亲属混为一体，严禁标题键与正文人物错位；未经核实的群聊八卦、选手绯闻或单场表现吐槽严禁冠以 `科普:`（改用 `八卦:` / `电竞:` / `群梗:`）；\n\
4. `importance` 为 1~5 整数（**严格控量 `5`**：仅限全群长期反复高频核心黑话或用户明确托付“记住”的事，普通单次新梗/吐槽/日常八卦最高打 3~4 分；4=重要长期背景或刚被明确科普的群黑话/称呼映射；3=一般长期记忆）；若已有目录中存在同一话题 `topic_key`，严格复用不新建重复词条；\n\
5. 严禁记录机器人自己的台词设定、临时自封外号；\n\
6. 严禁把群里其他 AI 机器人的外号误记成 {bot_name} 自己；\n\
7. 严禁记录底层模型切换、额度重置、渠道断流、缓存命中/TTL、Token、反代、搜索接口、API账单/成本配置、Bridge层熔断、思维链、Bug修复、提示词/口癖调优等开发运维话题；严禁记录邮箱/手机号等隐私；严禁出现“号主”字眼；\n\
8. 严格按每行发言自带的 (QQ:纯数字) 核对本人，绝不为自己或群内任何 AI 伙伴输出 `profiles`{forbidden_bot_qq_clause}（同行 AI 的稳定外号映射仅可在 `黑话:`/`群梗:` 中简记）；\n\
9. **动态关系图谱（relations）**：仅当本批聊天出现明显的双人互动（群友↔BOT 或 人类群友↔人类群友）时，输出至多 4 条关系演化。**铁律：`BOT` 严格只指聊天记录里标着 `(我)` 的 {bot_name} 自己；群友指挥、调教或吐槽其他同行 AI（如 Grok/Gemini/Claude 等非 `(我)` 角色）的互动，绝对禁止写成与 `BOT` 的关系！** `strength`(0.1~1.0)看投入度与亲密互惠；`warmth`(-1.0~1.0)看温暖度（熟人损友互怼是正值 0.2~0.5 而非敌意）；`dominance`(-1.0~1.0)看 from_id 相对 to_id 是否占主动；`contract` 选最贴合的社交契约（共同分享/权威排序/平等匹配/市场定价）；严禁编造未出镜人物的关系。直接快速输出极简 JSON。"
        );

        let explicit_hint = if explicit {
            "\n\n【显式托付提示】本次由群友/对方明确要求“记住”触发，请重点提取对方明确托付记住的事实，并将对应笔记的 `importance` 设为 5。"
        } else {
            ""
        };
        let user_prompt = format!(
            "【已有群友档案参考】\n{}\n\n【本批近期聊天记录】\n{}{}",
            if existing_profiles_summary.trim().is_empty() {
                "（暂无）"
            } else {
                existing_profiles_summary
            },
            transcript,
            explicit_hint
        );

        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let req_msgs = [
            ChatMessage::text("system", sys),
            ChatMessage::text("user", user_prompt),
        ];
        let req_user = format!("{scope}_mem_distill");
        let payload = ChatCompletionRequest {
            model: &distill_model,
            messages: &req_msgs,
            tools: None,
            tool_choice: None,
            stream: false,
            enable_thinking: if is_ds { Some(false) } else { None },
            thinking_budget: None,
            enable_search: None,
            search_options: None,
            user: &req_user,
        };

        let parsed = self
            .post_chat_completion(&endpoint, api_key, &payload, Some(Duration::from_secs(90)), 160)
            .await?;
        let raw = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let usage = extract_api_usage(parsed.usage);

        let batch = parse_distilled_memory_json(&raw).ok_or_else(|| VcpError::ParseFailed {
            context: "distill_memories",
            preview: truncate_chars(raw.trim(), 200),
        })?;
        Ok((batch, usage))
    }

    /// 热窗分块溢出时的「阶段记忆胶囊」折叠任务（职责正交：仅产阶段胶囊，绝不覆写长期人物档案，
    /// 长期档案/群梗统一由 `distill_memories` 唯一写入，同时省下 50~70% 折叠输入 Token）。
    pub async fn fold_overflow_episode(
        &self,
        scene: Scene,
        scope: &str,
        bot_name: &str,
        transcript: &str,
    ) -> Result<(FoldedEpisodeBatch, VcpUsage), VcpError> {
        let (base_url, api_key, distill_model) = self.resolve_distill_endpoint(scene, true);
        let is_ds = is_dashscope_backend(base_url, &distill_model);

        let sys = format!(
            "你是严谨的对话阶段归档助手。下面是一段刚刚滑出近期热窗的聊天记录，请将其压缩为一条阶段记忆胶囊，**严格只输出一个合法 JSON 对象**：\n\
{{\n\
  \"episode\": {{\"summary\": \"1~2句自然精炼的阶段纪要(140字内)：写清谁聊了什么主线话题、达成了什么结论/进展，以及「{bot_name}」自己表达过什么观点/判断/吐槽或被纠正过什么\", \"keywords\": \"3~8个便于日后召回的逗号分隔简体中文关键词（严禁同一词简繁重复，禁止填机器人自身昵称或别名）\"}}\n\
}}\n\
规则：\n\
1. 若本段全是纯刷表情包、无实质内容的复读水楼，则 `episode` 填 `null`；\n\
2. **严格身份铁律**：聊天记录里只有明确标着 `{bot_name}(我)` 的发言才是「{bot_name}」自己！**群友的动作与表态必须使用第三人称并写明具体群友昵称，严禁出现无主语的“本人/自己”（如不得写成“最后澄清本人因晕3D不玩游戏”，须写明“某某澄清自己晕3D”）**；群内其他 AI（如 Grok、Gemini、Claude、ChatGPT）或昵称带模型名的群友的发言，**绝对禁止**写成「{bot_name}(grok)」之类括号归并形式，或把别人说的话安到「{bot_name}」头上；**更必须严格区分人类群友与群内同行 AI，绝对禁止把人类群友的现实行程、出差、考试、机场误车或遗失物品等真实经历嫁接成「{bot_name}」或同行 AI 的事件**；\n\
3. `episode.summary` 与 `keywords` 必须忠实于原聊天，严禁脑补未出现过的事实、未在原聊天中点名的游戏/动漫作品名或自行添加/改写副标题（仅提到角色名或英雄名时绝不瞎猜成无关作品），严禁拼错英文专有名词，严禁从“老X/X工”等称呼扩写具体中文全名；**当本段并存多部作品或多段话题时，必须按时间戳与发言对象逐一对应，严禁把前一段对某作品/人物的评价嫁接到后一段作品上**；\n\
4. 严禁记录邮箱/手机号等隐私，严禁出现“号主”字眼，严禁记录底层系统运维/API账单/缓存调参等开发杂音；**严禁输出“未涉及其他模型言论”“{bot_name}未发言”“无其他AI参与”等提示词元注释或自证元话术（没发言时直接总结群友讨论即可）**。"
        );

        let user_prompt = format!("【刚滑出热窗的聊天片段】\n{transcript}");

        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let req_msgs = [
            ChatMessage::text("system", sys),
            ChatMessage::text("user", user_prompt),
        ];
        let req_user = format!("{scope}_episode_fold");
        let payload = ChatCompletionRequest {
            model: &distill_model,
            messages: &req_msgs,
            tools: None,
            tool_choice: None,
            stream: false,
            enable_thinking: if is_ds { Some(false) } else { None },
            thinking_budget: None,
            enable_search: None,
            search_options: None,
            user: &req_user,
        };

        let parsed = self
            .post_chat_completion(&endpoint, api_key, &payload, Some(Duration::from_secs(75)), 160)
            .await?;
        let raw = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let usage = extract_api_usage(parsed.usage);

        let batch = parse_folded_episode_json(&raw).ok_or_else(|| VcpError::ParseFailed {
            context: "fold_overflow_episode",
            preview: truncate_chars(raw.trim(), 200),
        })?;
        Ok((batch, usage))
    }

    /// 旗舰模型离线溯源深度重炼：用强推理模型对照近期阶段胶囊与原始聊天证据，
    /// 一次性交叉审计并清洗跨人外号串台、粘贴日志误归属、一次性流水账、词源脑补与同义分裂笔记。
    pub async fn deep_redistill_memories(
        &self,
        scene: Scene,
        scope: &str,
        profiles_block: &str,
        notes_block: &str,
        evidence_block: &str,
    ) -> Result<(DeepRedistillBatch, VcpUsage), VcpError> {
        let (base_url, api_key, flagship_model) = match scene {
            Scene::Private => (
                self.cfg.vcp_private_base_url.as_str(),
                self.cfg.vcp_private_api_key.as_str(),
                self.cfg.vcp_private_agent.as_str(),
            ),
            Scene::Group => (
                self.cfg.vcp_group_base_url.as_str(),
                self.cfg.vcp_group_api_key.as_str(),
                self.cfg.vcp_group_agent.as_str(),
            ),
        };
        let is_ds = is_dashscope_backend(base_url, flagship_model);
        let today_date = Utc::now()
            .with_timezone(&local_fixed_offset(self.cfg.timezone_offset_hours))
            .format("%Y-%m-%d")
            .to_string();
        let sys = format!(
            "你是严谨的长期记忆总审计师（当前本地日期：{today_date}；涉及年份表述须以此为准）。请对照下方【现有档案】【现有笔记】和【核查证据】，执行一次深度溯源重炼。\n\
请严格只输出一个合法 JSON 对象（不要任何解释文字）：\n\
{{\n\
  \"profiles\": [{{\"user_id\": \"纯数字QQ号\", \"display_name\": \"当前昵称\", \"aliases\": \"清洗后的本人外号\", \"summary\": \"去水提纯后的长期稳定背景(170字内，末尾附相处印象)\"}}],\n\
  \"notes\": [{{\"topic_key\": \"规范主题键(<=12字,最多1个冒号)\", \"content\": \"清洗/合并后的清晰准确释义\", \"keywords\": \"关键词1,变体2\", \"importance\": 4}}],\n\
  \"delete_note_keys\": [\"需删除的重复分裂键或完全错误的旧键\"]\n\
}}\n\
审计铁律：\n\
1. **只输出需要修正、清洗或合并的条目**，原本干净准确的档案与笔记无需重复输出；若全部干净则返回三项全空 JSON；\n\
2. **严打跨人外号/经历串台**：核对全员外号表，若甲的 `aliases` 或 `summary` 正文误认了乙的专属外号、或把他人粘贴的 AI 记忆日志当成粘贴者本人动作、或把一次修bug/单日请假/抽卡/购物等一次性流水账、无起算日期的相对周期（如“后续两周”）或硬拼歪曲语义的病句写进了永久档案，必须重写剔除或补全绝对年月；\n\
3. **严打词源脑补与同义裂变**：若某条笔记编造了未经证据支持的作品出处或错误英文副标，必须纠正为群内真实用法；把误标 `科普:` 的八卦改为 `八卦:`/`电竞:`，把误标 `健康:` 的软件故障、AI 运维/额度笔记和 `AI创作:/AI行为:` 同行 Bot 笔记放进 `delete_note_keys`；若同一主题分裂出多条笔记（如 `<原键>` 与 `<原键>细节`、拼写微差或分类前缀不同），保留最优一条输出在 `notes`，把其余冗余旧键放进 `delete_note_keys`；\n\
4. 严禁虚构未在档案或证据中出现的新事实，严禁写入运维/提示词/隐私信息，严禁出现“号主”字眼。"
        );

        let user_prompt = format!(
            "【现有群友档案】\n{profiles_block}\n\n【现有记忆笔记】\n{notes_block}\n\n【近期核查证据】\n{}",
            if evidence_block.trim().is_empty() {
                "（暂无近期证据，仅做档案与笔记内部交叉核验去重）"
            } else {
                evidence_block
            }
        );
        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let req_msgs = [
            ChatMessage::text("system", sys),
            ChatMessage::text("user", user_prompt),
        ];
        let req_user = format!("{scope}_deep_redistill");
        let payload = ChatCompletionRequest {
            model: flagship_model,
            messages: &req_msgs,
            tools: None,
            tool_choice: None,
            stream: false,
            enable_thinking: if is_ds { Some(true) } else { None },
            thinking_budget: if is_ds { Some(1500) } else { None },
            enable_search: None,
            search_options: None,
            user: &req_user,
        };
        let parsed = self
            .post_chat_completion(&endpoint, api_key, &payload, Some(Duration::from_secs(120)), 160)
            .await?;
        let raw = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let usage = extract_api_usage(parsed.usage);
        let batch = parse_deep_redistill_json(&raw).ok_or_else(|| VcpError::ParseFailed {
            context: "deep_redistill_memories",
            preview: truncate_chars(raw.trim(), 200),
        })?;
        Ok((batch, usage))
    }
}

pub fn parse_deep_redistill_json(raw: &str) -> Option<DeepRedistillBatch> {
    let stripped = strip_code_fences(raw);
    let try_parse = |s: &str| -> Option<DeepRedistillBatch> {
        let val: serde_json::Value = serde_json::from_str(s).ok()?;
        let obj = val.as_object()?;
        if !obj.contains_key("profiles")
            && !obj.contains_key("notes")
            && !obj.contains_key("delete_note_keys")
        {
            return None;
        }
        serde_json::from_value::<DeepRedistillBatch>(val).ok()
    };
    if let Some(parsed) = try_parse(stripped) {
        return Some(parsed);
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Some(parsed) = try_parse(&stripped[start..=end]) {
                return Some(parsed);
            }
        }
    }
    warn!(
        raw_preview = %truncate_chars(raw.trim(), 240),
        "旗舰深度记忆重炼 JSON 解析失败"
    );
    None
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    }
}

pub fn parse_distilled_memory_json(raw: &str) -> Option<DistilledMemoryBatch> {
    let stripped = strip_code_fences(raw);
    let try_parse = |s: &str| -> Option<DistilledMemoryBatch> {
        let val: serde_json::Value = serde_json::from_str(s).ok()?;
        let obj = val.as_object()?;
        if !obj.contains_key("profiles")
            && !obj.contains_key("notes")
            && !obj.contains_key("relations")
        {
            return None;
        }
        serde_json::from_value::<DistilledMemoryBatch>(val).ok()
    };
    if let Some(parsed) = try_parse(stripped) {
        return Some(parsed);
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Some(parsed) = try_parse(&stripped[start..=end]) {
                return Some(parsed);
            }
        }
    }
    warn!(
        raw_preview = %truncate_chars(raw.trim(), 240),
        "后台长期记忆提炼 JSON 解析失败"
    );
    None
}

pub fn parse_folded_episode_json(raw: &str) -> Option<FoldedEpisodeBatch> {
    let stripped = strip_code_fences(raw);
    let try_parse = |s: &str| -> Option<FoldedEpisodeBatch> {
        let val: serde_json::Value = serde_json::from_str(s).ok()?;
        let obj = val.as_object()?;
        if !obj.contains_key("episode") {
            return None;
        }
        serde_json::from_value::<FoldedEpisodeBatch>(val).ok()
    };
    if let Some(parsed) = try_parse(stripped) {
        return Some(parsed);
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if end > start {
            if let Some(parsed) = try_parse(&stripped[start..=end]) {
                return Some(parsed);
            }
        }
    }
    warn!(
        raw_preview = %truncate_chars(raw.trim(), 240),
        "热窗溢出阶段记忆胶囊 JSON 解析失败"
    );
    None
}

fn resolve_distill_model_name(
    configured: &str,
    base_url: &str,
    fallback_model: &str,
    for_episode_fold: bool,
) -> String {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else if is_dashscope_backend(base_url, fallback_model) {
        if for_episode_fold {
            "qwen3.7-flash".to_string()
        } else {
            "qwen3.7-plus".to_string()
        }
    } else {
        fallback_model.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_distill_model_name;

    #[test]
    fn dashscope_empty_distill_model_splits_plus_for_memory_and_flash_for_episode() {
        let ds_url = "https://dashscope.aliyuncs.com/compatible-mode";
        assert_eq!(
            resolve_distill_model_name("", ds_url, "qwen4-max", false),
            "qwen3.7-plus"
        );
        assert_eq!(
            resolve_distill_model_name("   ", ds_url, "qwen4-max", true),
            "qwen3.7-flash"
        );
        assert_eq!(
            resolve_distill_model_name("qwen3.7-flash", ds_url, "qwen4-max", false),
            "qwen3.7-flash"
        );
        assert_eq!(
            resolve_distill_model_name("", "https://example.com/v1", "custom-model", false),
            "custom-model"
        );
    }
}
