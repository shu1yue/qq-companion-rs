use super::protocol::{extract_api_usage, ChatCompletionRequest, ChatMessage};
use super::{is_dashscope_backend, VcpClient, VcpError};
use crate::models::{Scene, VcpUsage};
use crate::util::truncate_chars;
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
        let distill_model = if !self.cfg.memory_distill_model.trim().is_empty() {
            self.cfg.memory_distill_model.trim().to_string()
        } else if is_dashscope_backend(base_url, fallback_model) {
            if for_episode_fold {
                "qwen3.7-flash".to_string()
            } else {
                "qwen3.7-plus".to_string()
            }
        } else {
            fallback_model.to_string()
        };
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

        let bot_name = self.cfg.bot_primary_name();
        let sys = format!(
            "你是严谨的长期记忆整理助手。请从下面的聊天记录中，**只提取明确、高置信度、具有长期参考价值的事实**，绝不脑补、绝不记录一次性闲聊废话。\n\
请严格只输出一个合法 JSON 对象（不要任何解释文字）：\n\
{{\n\
  \"profiles\": [\n\
    {{\"user_id\": \"纯数字QQ号\", \"display_name\": \"当前群昵称\", \"aliases\": \"外号1、外号2\", \"summary\": \"合并旧档案后的极精炼长期背景(160字内，涵盖作息/偏好/常用设备/常玩游戏/习惯等明确事实，并在末尾附极短一句相处印象如：相处印象：爱互怼的嘴硬损友/聊得来的熟人)\"}}\n\
  ],\n\
  \"notes\": [\n\
    {{\"topic_key\": \"简短稳定主题键(如: 阿明作息 / 群梗:摸鱼 / 称呼:老林)\", \"content\": \"一句话清晰事实或黑话释义\", \"keywords\": \"关键词1,变体词2,关键词3\", \"importance\": 4}}\n\
  ],\n\
  \"relations\": [\n\
    {{\"from_id\": \"纯数字QQ号或BOT(仅代表{bot_name}自己)\", \"to_id\": \"对方纯数字QQ号\", \"strength\": 0.60, \"warmth\": 0.35, \"dominance\": 0.0, \"contract\": \"共同分享|权威排序|平等匹配|市场定价\", \"note\": \"一句话社交默契或互动近况(35字内)\"}}\n\
  ]\n\
}}\n\
规则：\n\
1. 若没有值得长期记住的新事实，直接返回 {{\"profiles\":[],\"notes\":[],\"relations\":[]}}；\n\
2. 人物档案中 `aliases` 只填群友明确互称的外号（如 阿明、老林），必须严格核对 `(QQ:纯数字)` 本人自称或他人明确点名，**严禁把甲的外号、游戏偏好或经历串写到乙的档案里**；`summary` 需在已有档案基础上更新合并，不丢旧重点（但若本批聊天中本人或群友明确纠正了旧档案里的错误事实，如饮食/习惯/称呼等，必须立即删改旧错信息，绝不保留已被证伪的旧条目）；末尾的“相处印象”根据长期真实互动自然缓慢演化；\n\
3. **重点沉淀群内黑话与科普过的暗梗**：若聊天中反复出现特定群梗/谐音称呼或有群友专门科普解释了某个暗梗，务必提炼进 `notes`（`topic_key` 用 `群梗:<词>` / `黑话:<词>` / `称呼:<词>`，或在已有目录中严格复用原 `topic_key`，`keywords` 写齐原词与常见谐音变体）；\n\
4. `importance` 为 1~5 整数（5=核心高频群梗或用户明确托付记住的事，4=重要长期背景或刚被科普的群黑话/称呼映射，3=一般长期记忆）；若已有目录中存在同一话题 `topic_key`，严格复用不新建重复词条；\n\
5. 严禁记录机器人自己的台词设定、临时自封外号；\n\
6. 严禁把群里其他 AI 机器人的外号误记成 {bot_name} 自己；\n\
7. 严禁记录底层模型切换、缓存命中、Token、反代、搜索接口、API账单、思维链、Bug修复、提示词调优等开发运维话题；严禁记录邮箱/手机号等隐私；严禁出现“号主”字眼；\n\
8. 严格按每行发言自带的 (QQ:纯数字) 核对本人，绝不把人类群友与群内 AI 伙伴混写进 `profiles`（同行 AI 的外号映射只记进 `notes`）；\n\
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
        let payload = ChatCompletionRequest {
            model: distill_model,
            messages: vec![
                ChatMessage::text("system", sys),
                ChatMessage::text("user", user_prompt),
            ],
            tools: None,
            tool_choice: None,
            stream: false,
            enable_thinking: if is_ds { Some(false) } else { None },
            thinking_budget: None,
            enable_search: None,
            search_options: None,
            user: format!("{scope}_mem_distill"),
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
  \"episode\": {{\"summary\": \"1~2句自然精炼的阶段纪要(140字内)：写清谁聊了什么主线话题、达成了什么结论/进展，以及「{bot_name}」自己表达过什么观点/判断/吐槽或被纠正过什么\", \"keywords\": \"3~8个便于日后召回的逗号分隔关键词（禁止填机器人自身昵称或别名）\"}}\n\
}}\n\
规则：\n\
1. 若本段全是纯刷表情包、无实质内容的复读水楼，则 `episode` 填 `null`；\n\
2. **严格身份铁律**：聊天记录里只有明确标着 `{bot_name}(我)` 的发言才是「{bot_name}」自己！群内其他 AI（如 Grok、Gemini、Claude、ChatGPT）或昵称带模型名的群友的发言，**绝对禁止**写成「{bot_name}(grok)」之类括号归并形式，或把别人说的话安到「{bot_name}」头上；\n\
3. `episode.summary` 必须忠实于原聊天，严禁脑补未出现过的事实；\n\
4. 严禁记录邮箱/手机号等隐私，严禁出现“号主”字眼，严禁记录底层系统运维/API账单/缓存调参等开发杂音。"
        );

        let user_prompt = format!("【刚滑出热窗的聊天片段】\n{transcript}");

        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let payload = ChatCompletionRequest {
            model: distill_model,
            messages: vec![
                ChatMessage::text("system", sys),
                ChatMessage::text("user", user_prompt),
            ],
            tools: None,
            tool_choice: None,
            stream: false,
            enable_thinking: if is_ds { Some(false) } else { None },
            thinking_budget: None,
            enable_search: None,
            search_options: None,
            user: format!("{scope}_episode_fold"),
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
