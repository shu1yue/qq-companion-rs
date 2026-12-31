use super::prompt_builder::{build_group_messages, build_private_messages, format_local_now};
use super::protocol::{
    extract_api_usage, AssistantToolCall, ChatCompletionRequest, ChatMessage, ContentPart,
    DashScopeSearchOptions, ImageUrlDetail, MessageContent,
};
use super::routing::{resolve_chat_route, resolve_max_tool_rounds};
use super::tools::{
    append_round_tool_results, apply_round_output_budget, collect_allowlist_urls, ToolCallOutput,
    ToolExecutionContext, ToolRegistry,
};
use super::{SemanticRouteHint, VcpCallError, VcpClient, VcpError};
use crate::config::CacheMode;
use crate::media::ResolvedImage;
use crate::models::{
    GeneratedImageAttachment, NormalizedMessage, Scene, TriggerKind, VcpResult, VcpUsage,
};
use crate::util::lock_unpoisoned;
use crate::web_search::extract_http_urls_from_text;
use chrono::Utc;
use futures_util::future::join_all;
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_PARALLEL_TOOLS_PER_ROUND: usize = 2;
/// 强制首轮调工具（仅产搜索词、不面向用户回复）的精简思考预算，节省中间轮输出 Token。
const FORCED_TOOL_ROUND0_THINK_BUDGET: u32 = 256;

#[derive(Clone, Copy)]
struct Explicit1hPinCtx {
    active_group: bool,
    pin_warm: bool,
    has_images: bool,
    layer1a_hash: u64,
}

enum PhotoScreenOutcome {
    Proceed(VcpUsage),
    Reject(VcpResult),
}

impl VcpClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn complete(
        &self,
        msg: &NormalizedMessage,
        effective_text: &str,
        images: &[ResolvedImage],
        trigger: TriggerKind,
        group_context_block: Option<&str>,
        target_speaker_aliases: Option<&str>,
        target_speaker_history: Option<&str>,
        quoted_message_summary: Option<&str>,
        layer1_memory_block: Option<&str>,
        layer1_episodes_block: Option<&str>,
        dynamic_memory_block: Option<&str>,
        relayed_video_notes: Option<&str>,
        private_history: &[(String, String)],
        route_hint: Option<&SemanticRouteHint>,
    ) -> Result<VcpResult, VcpCallError> {
        let now_str = format_local_now(self.cfg.timezone_offset_hours);
        let route = resolve_chat_route(
            &self.cfg,
            msg.scene,
            trigger,
            effective_text,
            images,
            relayed_video_notes.is_some(),
            route_hint,
        );
        let registry = ToolRegistry::from_clients(
            &self.cfg,
            self.web_search.as_ref(),
            self.video_relay.as_ref(),
        );

        let scope = msg.session_key();
        let cache_layer1a_1h = msg.scene == Scene::Group
            && !msg
                .group_id
                .as_deref()
                .is_some_and(|g| self.cfg.mention_only_group_ids.contains(g));
        let layer1a_trimmed = layer1_memory_block.map(str::trim).unwrap_or("");
        let has_images = !images.is_empty();
        let pin_ctx = if route.is_dashscope
            && self.cfg.cache_mode == CacheMode::Explicit1h
            && cache_layer1a_1h
            && !layer1a_trimmed.is_empty()
        {
            let h = Self::hash_text(layer1a_trimmed);
            let warm = self.is_1h_pin_warm(&scope, &route.target_model, h, Utc::now().timestamp());
            Explicit1hPinCtx { active_group: true, pin_warm: warm, has_images, layer1a_hash: h }
        } else {
            Explicit1hPinCtx { active_group: false, pin_warm: false, has_images, layer1a_hash: 0 }
        };
        let bp3_window = pin_ctx
            .pin_warm
            .then_some((self.cfg.group_window_min, self.cfg.group_window_max));

        let mut messages = match msg.scene {
            Scene::Private => build_private_messages(
                &self.prompts.private_system_prompt(),
                effective_text, images, route.is_dashscope, self.cfg.cache_mode, &now_str,
                &route.target_model, quoted_message_summary, layer1_memory_block,
                layer1_episodes_block, dynamic_memory_block, relayed_video_notes,
                private_history, route_hint,
            ),
            Scene::Group => build_group_messages(
                &self.prompts.group_system_prompt(), &self.cfg.owner_qq, msg,
                effective_text, images, route.is_dashscope, self.cfg.cache_mode,
                cache_layer1a_1h, bp3_window, trigger, &now_str, &route.target_model,
                group_context_block, target_speaker_aliases, target_speaker_history,
                quoted_message_summary, layer1_memory_block, layer1_episodes_block,
                dynamic_memory_block, relayed_video_notes, route_hint,
            ),
        };

        let endpoint = format!("{}/chat/completions", route.base_url.trim_end_matches('/'));
        let pre_screen_usage = match self
            .maybe_screen_group_random_photo(
                msg.scene,
                trigger,
                images,
                &route,
                route_hint,
                &endpoint,
                &scope,
            )
            .await?
        {
            PhotoScreenOutcome::Proceed(usage) => usage,
            PhotoScreenOutcome::Reject(result) => return Ok(result),
        };

        let has_fc_tools = !registry.is_empty();
        // 恒定顺序工具数组：同一配置下跨触发类型一字不变，彻底保护 DashScope KV Prefix Cache
        let fixed_tool_schemas = has_fc_tools.then(|| registry.schemas());
        let has_uninspected_media_ref = registry.has_inspect_media()
            && trigger != TriggerKind::GroupRandom
            && relayed_video_notes.is_none()
            && (effective_text.contains("[媒体#M")
                || quoted_message_summary.is_some_and(|q| q.contains("[媒体#M")));

        // GroupRandom 限 1 轮，GroupFollowUp 1~2 轮，GroupMention/Private 开生图时放宽至 4 轮防查完资料没轮次画图
        let max_rounds = resolve_max_tool_rounds(has_fc_tools, registry.has_image_gen(), trigger, route.ds_think_budget);

        let mut allowed_fetch_urls = build_initial_url_allowlist(
            effective_text, quoted_message_summary, group_context_block, private_history,
        );

        let started_at = Instant::now();
        let budget_pad = if registry.has_image_gen() && matches!(trigger, TriggerKind::GroupMention | TriggerKind::PrivateChat) { 60 } else { 30 };
        let overall_budget = Duration::from_secs(self.cfg.model_timeout_seconds.max(60) + budget_pad);
        let (raw_text, mut total_usage, generated_images) = match self
            .run_completion_loop(
                &endpoint, &route, &registry, fixed_tool_schemas, &mut messages,
                &mut allowed_fetch_urls, &msg.sender_id, &scope, trigger, pin_ctx,
                max_rounds, has_uninspected_media_ref, quoted_message_summary,
                group_context_block, private_history, images, started_at, overall_budget,
            )
            .await
        {
            Ok(triple) => triple,
            Err(mut call_err) => {
                if !pre_screen_usage.is_empty() {
                    call_err.partial_usage.add_assign(&pre_screen_usage);
                }
                return Err(call_err);
            }
        };
        if !pre_screen_usage.is_empty() {
            total_usage.add_assign(&pre_screen_usage);
        }

        Ok(VcpResult {
            raw_text,
            usage: total_usage,
            model: route.target_model,
            generated_images,
        })
    }

    /// 在配额预占之前执行低成本视觉 Flash 晒图初筛，避免被拦截的水图白扣主模型日额度与体力。
    pub async fn pre_screen_group_random_photo(
        &self,
        scope: &str,
        images: &[ResolvedImage],
    ) -> Result<(bool, VcpUsage), VcpError> {
        let ep = format!("{}/chat/completions", self.cfg.vcp_group_base_url.trim_end_matches('/'));
        self.screen_group_random_photo_with_flash(&ep, &self.cfg.vcp_group_api_key, scope, images).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn maybe_screen_group_random_photo(
        &self,
        scene: Scene,
        trigger: TriggerKind,
        images: &[ResolvedImage],
        route: &super::routing::ChatRoutePlan<'_>,
        route_hint: Option<&SemanticRouteHint>,
        endpoint: &str,
        scope: &str,
    ) -> Result<PhotoScreenOutcome, VcpCallError> {
        let skip_gate = route_hint.is_some_and(|h| h.skip_vision_relay_gate);
        if !(scene == Scene::Group
            && trigger == TriggerKind::GroupRandom
            && !images.is_empty()
            && route.is_dashscope
            && !skip_gate
            && !self.cfg.vcp_vision_agent.trim().is_empty())
        {
            return Ok(PhotoScreenOutcome::Proceed(VcpUsage::default()));
        }
        match self
            .screen_group_random_photo_with_flash(endpoint, route.api_key, scope, images)
            .await
        {
            Ok((true, usage)) => Ok(PhotoScreenOutcome::Proceed(usage)),
            Ok((false, usage)) => Ok(PhotoScreenOutcome::Reject(VcpResult {
                raw_text: "<NO_REPLY>".to_string(),
                usage,
                model: self.cfg.vcp_vision_agent.clone(),
                generated_images: Vec::new(),
            })),
            Err(error) => Err(VcpCallError {
                error,
                partial_usage: VcpUsage::default(),
            }),
        }
    }

    /// 当未启用 Google 多模态晒图门禁时，用低成本视觉 Flash（限制 max_pixels=313600）初筛未点名晒图，
    /// 拦截无聊水图/表情包，避免直接唤醒旗舰主脑。
    async fn screen_group_random_photo_with_flash(
        &self,
        endpoint: &str,
        api_key: &str,
        scope: &str,
        images: &[ResolvedImage],
    ) -> Result<(bool, VcpUsage), VcpError> {
        let mut user_parts = Vec::with_capacity(images.len() + 1);
        user_parts.push(ContentPart::text("请快速判断这张群友未点名发出的图片是否值得吐槽/接梗。"));
        for img in images.iter().take(2) {
            user_parts.push(ContentPart::ImageUrl {
                image_url: ImageUrlDetail {
                    url: img.data_uri.clone(),
                },
                max_pixels: Some(313_600),
            });
        }
        let gate_messages = [
            ChatMessage::text(
                "system",
                "你是群聊晒图初筛员。若只是普通水图、无聊表情包、纯日常随手拍或看不清的杂图，严格输出 `[WORTH_COMMENT: NO]`；若是有趣截图、游戏战绩、热点新闻或明显梗图值得接话，输出 `[WORTH_COMMENT: YES]` 并用一句话概括画面。",
            ),
            ChatMessage::with_content("user", MessageContent::Parts(user_parts)),
        ];
        let gate_user = format!("{scope}_photo_gate");
        let payload = ChatCompletionRequest {
            model: &self.cfg.vcp_vision_agent,
            messages: &gate_messages,
            tools: None,
            tool_choice: None,
            response_format: None,
            stream: false,
            enable_thinking: Some(false),
            thinking_budget: None,
            enable_search: None,
            search_options: None,
            user: &gate_user,
        };
        let parsed = self
            .post_chat_completion(endpoint, api_key, &payload, Some(Duration::from_secs(20)), 500)
            .await?;
        let mut usage = extract_api_usage(parsed.usage);
        usage.relay_input_tokens = usage.input_tokens;
        usage.relay_output_tokens = usage.output_tokens;
        usage.relay_cache_hit_tokens = usage.cache_hit_tokens;
        let text = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        let upper = text.to_ascii_uppercase();
        let worth = !upper.contains("WORTH_COMMENT: NO") && !upper.contains("<NO_REPLY>");
        Ok((worth, usage))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_completion_loop(
        &self,
        endpoint: &str,
        route: &super::routing::ChatRoutePlan<'_>,
        registry: &ToolRegistry,
        fixed_tool_schemas: Option<Vec<serde_json::Value>>,
        messages: &mut Vec<ChatMessage>,
        allowed_fetch_urls: &mut HashSet<String>,
        sender_id: &str,
        scope: &str,
        trigger: TriggerKind,
        pin_ctx: Explicit1hPinCtx,
        max_rounds: usize,
        has_uninspected_media_ref: bool,
        quoted_message_summary: Option<&str>,
        group_context_block: Option<&str>,
        private_history: &[(String, String)],
        images: &[ResolvedImage],
        started_at: Instant,
        overall_budget: Duration,
    ) -> Result<(String, VcpUsage, Vec<GeneratedImageAttachment>), VcpCallError> {
        let has_fc_tools = !registry.is_empty();
        let mut total_usage = VcpUsage::default();
        let mut final_raw_text: Option<String> = None;
        let mut force_no_tools = false;
        let image_gen_used = AtomicBool::new(false);
        let generated_images = Mutex::new(Vec::<GeneratedImageAttachment>::new());
        let max_loop_iters = max_rounds + usize::from(has_fc_tools);

        let refund_pending_images = |imgs: &Mutex<Vec<GeneratedImageAttachment>>| {
            if let Some(store) = self.store.as_ref() {
                for att in lock_unpoisoned(imgs).drain(..) {
                    let _ = store.refund_image_gen_slot(&att.guard);
                }
            }
        };

        for round in 0..=max_loop_iters {
            let elapsed = started_at.elapsed();
            if elapsed >= overall_budget {
                refund_pending_images(&generated_images);
                return Err(VcpCallError {
                    error: VcpError::DeadlineExceeded {
                        elapsed_secs: elapsed.as_secs(),
                    },
                    partial_usage: total_usage,
                });
            }
            let round_timeout = (overall_budget - elapsed)
                .min(Duration::from_secs(self.cfg.model_timeout_seconds));

            let (tool_choice, enable_search, search_options) = build_round_tool_controls(
                registry,
                route,
                round,
                force_no_tools,
                has_uninspected_media_ref,
                !images.is_empty(),
            );

            let is_forced_tool_r0 = round == 0
                && tool_choice.as_ref().and_then(|v| v.get("type")).and_then(|v| v.as_str()) == Some("function");
            let round_think_budget = if !route.is_dashscope {
                None
            } else if is_forced_tool_r0 {
                route.ds_think_budget.map(|b| b.min(FORCED_TOOL_ROUND0_THINK_BUDGET))
            } else {
                route.ds_think_budget
            };
            let payload = ChatCompletionRequest {
                model: &route.target_model,
                messages: messages.as_slice(),
                tools: fixed_tool_schemas.as_deref(),
                tool_choice,
                response_format: None,
                stream: false,
                enable_thinking: route.is_dashscope.then_some(route.ds_enable_think),
                thinking_budget: round_think_budget,
                enable_search,
                search_options,
                user: scope,
            };

            let parsed = match self
                .post_chat_completion(endpoint, route.api_key, &payload, Some(round_timeout), 500)
                .await
            {
                Ok(p) => p,
                Err(error) => {
                    refund_pending_images(&generated_images);
                    return Err(VcpCallError { error, partial_usage: total_usage });
                }
            };
            let round_usage = extract_api_usage(parsed.usage);
            total_usage.add_assign(&round_usage);
            if round == 0 && pin_ctx.active_group && !pin_ctx.has_images {
                if !pin_ctx.pin_warm {
                    self.record_1h_pin(scope, &route.target_model, pin_ctx.layer1a_hash, Utc::now().timestamp());
                } else if round_usage.cache_hit_tokens == 0 && round_usage.input_tokens >= 1024 {
                    self.invalidate_1h_pin(scope, &route.target_model);
                }
            }

            let Some(choice_msg) = parsed.choices.into_iter().next().map(|c| c.message) else {
                refund_pending_images(&generated_images);
                return Err(VcpCallError { error: VcpError::EmptyChoices, partial_usage: total_usage });
            };

            let tool_calls = choice_msg.tool_calls.unwrap_or_default();
            if has_fc_tools && !tool_calls.is_empty() && round < max_rounds {
                messages.push(ChatMessage::assistant_tool_calls(String::new(), tool_calls.clone()));
                let mut outputs = self
                    .execute_tool_round(
                        registry, tool_calls, sender_id, scope, trigger, allowed_fetch_urls,
                        quoted_message_summary, group_context_block, private_history, images,
                        &image_gen_used, &generated_images, started_at, overall_budget,
                    )
                    .await;
                apply_round_output_budget(&mut outputs);
                let cache_last_tool_5m = route.is_dashscope
                    && self.cfg.cache_mode == CacheMode::Explicit1h
                    && round == 0
                    && round + 1 < max_rounds;
                let has_img_unused = registry.has_image_gen()
                    && matches!(trigger, TriggerKind::GroupMention | TriggerKind::PrivateChat)
                    && !image_gen_used.load(Ordering::Relaxed);
                append_round_tool_results(
                    messages, allowed_fetch_urls, &mut total_usage, outputs,
                    round + 1 == max_rounds, has_img_unused, cache_last_tool_5m,
                );
                continue;
            }

            if let Some(txt) = choice_msg.content.filter(|t| !t.trim().is_empty()) {
                final_raw_text = Some(txt);
                break;
            }
            if has_fc_tools && !tool_calls.is_empty() && !force_no_tools {
                force_no_tools = true;
                continue;
            }
            break;
        }

        let Some(raw_text) = final_raw_text else {
            refund_pending_images(&generated_images);
            return Err(VcpCallError { error: VcpError::EmptyChoices, partial_usage: total_usage });
        };
        let out_imgs = std::mem::take(&mut *lock_unpoisoned(&generated_images));
        Ok((raw_text, total_usage, out_imgs))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_round(
        &self,
        registry: &ToolRegistry,
        tool_calls: Vec<AssistantToolCall>,
        sender_id: &str,
        scope: &str,
        trigger: TriggerKind,
        allowed_fetch_urls: &HashSet<String>,
        quoted_summary: Option<&str>,
        group_context_block: Option<&str>,
        private_history: &[(String, String)],
        images: &[ResolvedImage],
        image_gen_used: &AtomicBool,
        generated_images: &Mutex<Vec<GeneratedImageAttachment>>,
        started_at: Instant,
        overall_budget: Duration,
    ) -> Vec<ToolCallOutput> {
        let now_ts = Utc::now().timestamp();
        let remaining = overall_budget.saturating_sub(started_at.elapsed());
        if remaining <= Duration::from_secs(2) {
            return tool_calls
                .into_iter()
                .map(|tc| ToolCallOutput::text(
                    tc.id,
                    "（本轮总体耗时已接近上限，未继续等待外部工具，请直接结合已有信息简洁作答）",
                ))
                .collect();
        }
        let tool_timeout = remaining
            .saturating_sub(Duration::from_secs(5))
            .max(Duration::from_millis(250));
        let exec_ctx = ToolExecutionContext {
            cfg: &self.cfg,
            api_http: Some(&self.http),
            web_search: self.web_search.as_ref(),
            video_relay: self.video_relay.as_ref(),
            store: self.store.as_ref(),
            ws_hub: self.ws_hub.as_ref(),
            sender_id,
            scope,
            trigger,
            now_ts,
            allowed_fetch_urls,
            quoted_summary,
            group_context_block,
            private_history,
            images,
            image_gen_used,
            generated_images,
        };
        let futs = tool_calls.into_iter().enumerate().map(|(idx, tc)| {
            let ctx = &exec_ctx;
            async move {
                if idx >= MAX_PARALLEL_TOOLS_PER_ROUND {
                    return ToolCallOutput::text(
                        tc.id,
                        "（已达到单轮并行工具调用上限，请优先结合前两条结果作答）",
                    );
                }
                let call_id = tc.id.clone();
                match tokio::time::timeout(
                    tool_timeout,
                    registry.execute(tc.id, tc.function.name.as_str(), &tc.function.arguments, ctx),
                )
                .await
                {
                    Ok(out) => out,
                    Err(_) => ToolCallOutput::text(
                        call_id,
                        "（该外部工具执行超时已中断等待，请直接基于已获取结果或现有信息作答，严禁编造未查到的内容）",
                    ),
                }
            }
        });
        join_all(futs).await
    }
}

fn build_round_tool_controls(
    registry: &ToolRegistry,
    route: &super::routing::ChatRoutePlan<'_>,
    round: usize,
    force_no_tools: bool,
    has_uninspected_media_ref: bool,
    has_images: bool,
) -> (
    Option<serde_json::Value>,
    Option<bool>,
    Option<DashScopeSearchOptions>,
) {
    let has_fc = !registry.is_empty();
    let tool_choice = if !has_fc {
        None
    } else if force_no_tools {
        Some(json!("none"))
    } else if round == 0
        && registry.has_web_search()
        && route.ds_forced_search
        && !has_uninspected_media_ref
        && !(has_images && (registry.has_reverse_image_search() || registry.has_image_gen()))
    {
        Some(json!({
            "type": "function",
            "function": { "name": "web_search" }
        }))
    } else {
        Some(json!("auto"))
    };

    let use_builtin_ds_search = round == 0
        && route.is_dashscope
        && route.ds_enable_web
        && !registry.has_web_search();
    let (enable_search, search_options) = if use_builtin_ds_search {
        (
            Some(true),
            Some(DashScopeSearchOptions {
                search_strategy: if route.ds_forced_search {
                    "max"
                } else {
                    "turbo"
                },
                forced_search: route.ds_forced_search,
            }),
        )
    } else {
        (None, None)
    };
    (tool_choice, enable_search, search_options)
}

fn build_initial_url_allowlist(
    effective_text: &str,
    quoted_message_summary: Option<&str>,
    group_context_block: Option<&str>,
    private_history: &[(String, String)],
) -> HashSet<String> {
    let mut allowed = HashSet::new();
    collect_allowlist_urls(&mut allowed, &extract_http_urls_from_text(effective_text));
    if let Some(q_sum) = quoted_message_summary {
        collect_allowlist_urls(&mut allowed, &extract_http_urls_from_text(q_sum));
    }
    if let Some(ctx_block) = group_context_block {
        collect_allowlist_urls(&mut allowed, &extract_http_urls_from_text(ctx_block));
    }
    for (_, hist_content) in private_history {
        collect_allowlist_urls(&mut allowed, &extract_http_urls_from_text(hist_content));
    }
    allowed
}
