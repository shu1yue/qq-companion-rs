use super::protocol::{extract_api_usage, ChatCompletionRequest, ChatMessage, ResponseFormat};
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
            "你是严谨的长期记忆整理助手（当前本地日期：{today_date}，年份表述必须以此为准）。只从群友对话中提取**明确、高置信、值得跨周记住**的事实；没有就返回 {{\"profiles\":[],\"notes\":[],\"relations\":[]}}。\n\
严格只输出一个合法 JSON 对象（不要任何解释文字）：\n\
{{\n\
  \"profiles\": [{{\"user_id\": \"纯数字QQ号\", \"display_name\": \"当前群昵称\", \"aliases\": \"外号1、外号2\", \"summary\": \"合并旧档案后的精炼长期背景(160字内)，末尾附极短一句「相处印象：…」\"}}],\n\
  \"notes\": [{{\"topic_key\": \"简短稳定主题键(<=12字,最多1个冒号)\", \"content\": \"一句话清晰事实或黑话释义\", \"keywords\": \"关键词1,变体2\", \"importance\": 3}}],\n\
  \"relations\": [{{\"from_id\": \"纯数字QQ号或BOT(仅代表{bot_name}自己)\", \"to_id\": \"对方纯数字QQ号\", \"strength\": 0.60, \"warmth\": 0.35, \"dominance\": 0.0, \"contract\": \"共同分享|权威排序|平等匹配|市场定价\", \"note\": \"一句话社交默契(35字内)\"}}]\n\
}}\n\
原则：\n\
1. **严格按 `(QQ:纯数字)` 归属个人**：绝不把甲的外号、经历、家人（如“老X”与“小X”）或粘贴日志串到乙头上；标着 `[同行AI:...]` 的行仅作对话语境（用于理解人类回复或复读了什么），严禁为其或群内同行 AI 建档{forbidden_bot_qq_clause}，也绝不把群友 `+1` 复读同行 AI 的玩梗当成人类本人自述，或把同行 AI 外号写成 {bot_name} 或人类的外号。\n\
2. **`profiles` 只留长期底色**：性格、常玩游戏、常用设备、作息、职业偏好与明确互称的本人稳定外号（不含物品词、泛称或一次性起哄）。不记单日流水账与过时未来计划；阶段安排锚定绝对年月；旧错被纠正时同步删改；压缩合并时不把不同游戏或对象拼歪。\n\
3. **`notes` 宁缺毋滥（常规自动提炼默认留空 `[]`，单批最多 0~2 条）**：只记群内独有、值得跨周记住的反复群梗/黑话、群友稳定外号映射、重要共同约定或明确托付。**一律丢弃**单次游戏版本/武器评价、通用科普、食谱、攻略教程、商品/AI 模型与套餐评测比价、一次性新闻传闻、单日吃喝病痛、开发运维/提示词/缓存/额度话题。`topic_key` 不超过 12 字且最多含 1 个冒号，已有同主题严格复用不裂变；分类须名副其实（不把八卦标成 `科普:`、不把软件故障标成 `健康:`、不建同行 AI 主角词条、不把 {bot_name} 写成“群友”）；不确定出处/全称/副标题时不脑补。`importance` 为 1~5，5 仅留给全群高频核心黑话或用户明确托付。\n\
4. **`relations`（最多 4 条）**：仅记录明显双人互动；`BOT` 严格只指标着 `(我)` 的 {bot_name} 自己，涉及同行 AI 的互动跳过不写。\n\
5. 绝不记录邮箱/手机号等隐私，绝不出现“号主”字眼。"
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
            response_format: is_ds.then_some(ResponseFormat::json_object()),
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
            preview: flatten_log_preview(&raw, 200),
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
            "你是严谨的对话阶段归档助手，将下方滑出热窗的聊天压缩为一条阶段记忆胶囊，严格只输出一个合法 JSON 对象（纯水楼/表情包则 `episode` 填 `null`）：\n\
{{\n\
  \"episode\": {{\"summary\": \"1~2句精炼纪要(140字内)：写明具体群友聊了什么、结论是什么，以及「{bot_name}」的观点或被纠正之处\", \"keywords\": \"4~8个逗号分隔的简体中文核心实体短词（以事件/游戏/产品/梗等话题词为主，人名最多2个，严禁全人名、简繁重复及机器人别名）\"}}\n\
}}\n\
原则：\n\
1. **身份清晰**：只有标着 `{bot_name}(我)` 的发言才是「{bot_name}」，标着 `[同行AI:...]` 的是同行 AI（不是人类群友）；人类群友用具体昵称写明主语（不用无主语“本人/自己”，不给群友昵称加书名号）；绝不把人类群友或家人的现实经历安到「{bot_name}」或同行 AI 头上。\n\
2. **忠实不拼歪**：仅在原文明确关联时绑定作品名、角色、副标题与人物，严禁把前段游戏名或评价嫁接到后段话题，也不脑补未出现的作品副标题或改写专有名词。\n\
3. **无杂音与元注释**：不记隐私、运维/账单/缓存杂音或“号主”字眼；没发言直接总结群友讨论，不写“{bot_name}未发言/无其他AI参与”等自证套话。"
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
            response_format: is_ds.then_some(ResponseFormat::json_object()),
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
            preview: flatten_log_preview(&raw, 200),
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
            response_format: None,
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
            preview: flatten_log_preview(&raw, 200),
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
        raw_preview = %flatten_log_preview(raw, 240),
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
        raw_preview = %flatten_log_preview(raw, 240),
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
        raw_preview = %flatten_log_preview(raw, 240),
        "热窗溢出阶段记忆胶囊 JSON 解析失败"
    );
    None
}

fn flatten_log_preview(raw: &str, max_chars: usize) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&flat, max_chars)
}

fn resolve_distill_model_name(
    configured: &str,
    base_url: &str,
    fallback_model: &str,
    _for_episode_fold: bool,
) -> String {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else if is_dashscope_backend(base_url, fallback_model) {
        "qwen3.7-plus".to_string()
    } else {
        fallback_model.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{flatten_log_preview, resolve_distill_model_name};

    #[test]
    fn dashscope_empty_distill_model_defaults_to_plus_for_memory_and_episode() {
        let ds_url = "https://dashscope.aliyuncs.com/compatible-mode";
        assert_eq!(
            resolve_distill_model_name("", ds_url, "qwen4-max", false),
            "qwen3.7-plus"
        );
        assert_eq!(
            resolve_distill_model_name("   ", ds_url, "qwen4-max", true),
            "qwen3.7-plus"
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

    #[test]
    fn flatten_log_preview_collapses_multiline_json() {
        let raw = "{\n  \"episode\": {\n    \"summary\": \"未闭合\n";
        assert_eq!(
            flatten_log_preview(raw, 200),
            "{ \"episode\": { \"summary\": \"未闭合"
        );
    }
}
