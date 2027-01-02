use super::{ToolCallOutput, ToolExecutionContext};
use crate::models::{GeneratedImageAttachment, TriggerKind};
use crate::store::{ImageGenReserveGuard, ImageGenReserveOutcome, Store};
use crate::util::lock_unpoisoned;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use tracing::warn;

/// 取消安全（cancel-safe）生图配额守卫：
/// 若 `generate_image_url().await` 在途被外层 `tokio::time::timeout` 取消或提前返回，
/// 只要尚未 `commit()` 移交至外发队列，`Drop` 就会自动执行 SQLite 退款与冷却还原，杜绝白扣计数。
struct PendingImageGenGuard<'a> {
    store: &'a Store,
    guard: Option<ImageGenReserveGuard>,
}

impl<'a> PendingImageGenGuard<'a> {
    fn new(store: &'a Store, guard: ImageGenReserveGuard) -> Self {
        Self {
            store,
            guard: Some(guard),
        }
    }

    fn commit(mut self) -> ImageGenReserveGuard {
        self.guard
            .take()
            .expect("PendingImageGenGuard committed more than once")
    }

    fn refund_now(mut self) {
        if let Some(g) = self.guard.take() {
            let _ = self.store.refund_image_gen_slot(&g);
        }
    }
}

impl Drop for PendingImageGenGuard<'_> {
    fn drop(&mut self) {
        if let Some(g) = self.guard.take() {
            let _ = self.store.refund_image_gen_slot(&g);
            warn!("generate_image 执行被超时或任务取消中断，已通过 RAII 守卫自动退还生图配额");
        }
    }
}

pub(super) fn generate_image_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "generate_image",
            "description": "使用阿里云百炼 Qwen-Image-3.5 生成全新图片，或基于本轮附带/引用的图片进行图生图与局部编辑（P图/换风格/加元素/改背景）。严格限制：仅当对方明确要求你画图、生图、出图或 P 图改图时才可调用；普通闲聊、随机插嘴或仅讨论别人发的图时绝对禁止调用。",
            "parameters": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "具体克制的画面/编辑导演词（<=800字；后端已关闭自动扩写，请由你直接写清细节）。按题材遵守审美规范：\n1) 默认画风（二次元/动漫/游戏角色/幻想插画且对方未另行指定风格时）：锁定「精致日系轻薄涂或半厚涂（厚涂）插画风格」，写清细腻融入色块的柔和线稿、可见而轻盈的绘画笔触、清透自然的皮肤与层次发丝、有冷暖变化的暗部着色；用单一明确的自然主光源、柔和边缘光与空气透视、低至中饱和度的克制配色和电影感构图营造质感。严禁堆砌“精致唯美/梦幻光效/炫彩粒子/8K大师杰作/极致细节”等油腻空词，拒绝塑料磨皮感、橡胶高光、廉价网游立绘味与满屏光污染。\n2) 写实/摄影/生活恶搞题材（对方明确要实拍/照片/梗图时）：采用自然胶片或真实抓拍质感（自然环境光、真实材质肌理与合理景深），不强套插画风；若对方明确指定了特定画风（如像素/水墨/简笔画），以对方要求为准。\n3) 改图/图生图（填写 reference_image_indices 时）：只写清要修改的局部元素，并显式说明“严格保持原图画风、笔触、光影与人物特征”。"
                    },
                    "aspect_ratio": {
                        "type": "string",
                        "enum": ["1:1", "16:9", "9:16", "4:3", "3:4"],
                        "description": "输出画幅比例：头像/表情/方图选 1:1（默认），横屏壁纸/场景选 16:9，竖屏手机壁纸/全身立绘选 9:16 或 3:4。"
                    },
                    "reference_image_indices": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 1 },
                        "maxItems": 3,
                        "description": "可选：改图/图生图时填写要参考的本轮附带图片序号（1-based，如 [1] 表示修改第 1 张图，最多 3 张）；纯文生图请勿填写或留空。"
                    }
                },
                "required": ["prompt"]
            }
        }
    })
}

pub(super) async fn execute_generate_image(
    call_id: String,
    raw_args: &str,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    if !matches!(ctx.trigger, TriggerKind::PrivateChat | TriggerKind::GroupMention) {
        return ToolCallOutput::text(
            call_id,
            "（当前非明确点名画图请求，禁止主动生图；请正常用文字回复或输出 <NO_REPLY>）",
        );
    }

    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(_) => {
            return ToolCallOutput::text(
                call_id,
                "（generate_image 参数 JSON 格式无效，请用文字正常回应或让对方重新描述需求）",
            );
        }
    };
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return ToolCallOutput::text(
            call_id,
            "（缺少生图描述 prompt，请先确认对方想画什么再行动）",
        );
    }

    if ctx.image_gen_used.swap(true, Ordering::SeqCst) {
        return ToolCallOutput::text(
            call_id,
            "（本轮已经调用过一次 generate_image，单次回复最多尝试生图一次；请直接结合已有结果或坦诚说明情况回复群友，严禁重复重试或假装已发图）",
        );
    }

    let Some(store) = ctx.store else {
        ctx.image_gen_used.store(false, Ordering::SeqCst);
        return ToolCallOutput::text(call_id, "（生图配额存储未就绪，暂不可用）");
    };
    let Some(api_http) = ctx.api_http else {
        ctx.image_gen_used.store(false, Ordering::SeqCst);
        return ToolCallOutput::text(call_id, "（生图客户端未就绪，暂不可用）");
    };

    let is_owner = !ctx.cfg.owner_qq.is_empty() && ctx.sender_id == ctx.cfg.owner_qq;
    let guard = match store.try_reserve_image_gen_slot(
        ctx.scope,
        ctx.sender_id,
        is_owner,
        ctx.cfg.image_gen_daily_limit,
        ctx.cfg.image_gen_cooldown_seconds,
        ctx.now_ts,
    ) {
        Ok(ImageGenReserveOutcome::Reserved(g)) => g,
        Ok(ImageGenReserveOutcome::DailyLimitReached { used, limit }) => {
            ctx.image_gen_used.store(false, Ordering::SeqCst);
            return ToolCallOutput::text(
                call_id,
                format!(
                    "（今日群友公用画图额度已达上限 {used}/{limit} 张；请用自然随和、略带俏皮的口吻婉拒对方，说明今天大家的画图份额已经画满、明天再来继续画，严禁生硬报系统错误码，也切勿编造图片链接）"
                ),
            );
        }
        Ok(ImageGenReserveOutcome::CooldownActive { remaining_secs }) => {
            ctx.image_gen_used.store(false, Ordering::SeqCst);
            let hint = if remaining_secs >= 60 {
                format!("约 {} 分钟", (remaining_secs + 30) / 60)
            } else {
                format!("约 {remaining_secs} 秒")
            };
            return ToolCallOutput::text(
                call_id,
                format!(
                    "（对方刚刚画过一张，个人画图冷却还剩{hint}；请用自然随和的口吻轻松婉拒一下，提醒对方先歇一会儿、过会儿再来喊你画，严禁生硬报系统错误码或假装已发图）"
                ),
            );
        }
        Err(err) => {
            ctx.image_gen_used.store(false, Ordering::SeqCst);
            warn!(error = %err, "预占生图配额失败");
            return ToolCallOutput::text(call_id, "（生图配额校验异常，本次未生成图片）");
        }
    };

    let aspect_ratio = args.get("aspect_ratio").and_then(Value::as_str);
    let mut refs = Vec::new();
    if let Some(arr) = args.get("reference_image_indices").and_then(Value::as_array) {
        for idx_val in arr.iter().take(3) {
            if let Some(one_based) = idx_val.as_u64().and_then(|n| n.checked_sub(1)) {
                if let Some(img) = ctx.images.get(one_based as usize) {
                    refs.push(img);
                }
            }
        }
    }

    let pending_guard = PendingImageGenGuard::new(store, guard);
    match crate::image_gen::generate_image_url(api_http, ctx.cfg, prompt, aspect_ratio, &refs).await
    {
        Ok(out) => {
            lock_unpoisoned(ctx.generated_images).push(GeneratedImageAttachment {
                image_url: out.image_url,
                guard: pending_guard.commit(),
            });
            let mode_label = if out.input_images > 0 {
                format!("基于 {} 张参考图改图", out.input_images)
            } else {
                "文生图".to_string()
            };
            ToolCallOutput::text(
                call_id,
                format!(
                    "（已成功完成{mode_label}，尺寸 {}x{}，耗时 {:.1}s；图片将随你本条回复自动发往 QQ，请用简短自然的一句话交作业即可，严禁输出 Markdown 图片语法或编造链接）",
                    out.width,
                    out.height,
                    out.elapsed_ms as f64 / 1000.0
                ),
            )
        }
        Err(err) => {
            pending_guard.refund_now();
            warn!(error = %err, "generate_image 调用失败，已退还生图配额");
            ToolCallOutput::text(
                call_id,
                format!(
                    "（生图失败且未扣今日额度：{err}；本轮请勿重复调用 generate_image，请直接坦诚自然告知对方这次没画出来或触发了画面审核、稍后再试，严禁假装已经发图）"
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;

    #[tokio::test]
    async fn pending_guard_refunds_quota_and_cooldown_when_cancelled_mid_flight() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path(), 8).unwrap();
        let now_ts = chrono::Utc::now().timestamp();

        let guard = match store
            .try_reserve_image_gen_slot("group_70001", "20001", false, 1, 180, now_ts)
            .unwrap()
        {
            ImageGenReserveOutcome::Reserved(g) => g,
            other => panic!("expected Reserved, got {other:?}"),
        };
        assert_eq!(store.metrics_snapshot(now_ts).unwrap().image_gen_calls, 1);

        let timed = tokio::time::timeout(Duration::from_millis(50), async {
            let _pending = PendingImageGenGuard::new(&store, guard);
            tokio::time::sleep(Duration::from_secs(10)).await;
        })
        .await;
        assert!(timed.is_err(), "应当触发外层超时取消");

        assert_eq!(store.metrics_snapshot(now_ts).unwrap().image_gen_calls, 0);
        let retry_slot = store
            .try_reserve_image_gen_slot("group_70001", "20001", false, 1, 180, now_ts + 5)
            .unwrap();
        assert!(
            matches!(retry_slot, ImageGenReserveOutcome::Reserved(_)),
            "取消退款后非主人应可立即重新预占，不残留 180s 假冷却或假配额"
        );
    }
}
