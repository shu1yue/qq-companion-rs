# gemini-proxy — Vercel 东京节点（`hnd1`）Google Decisions 代理

本目录是部署在 Vercel 东京区域（`hnd1`）的极简无状态 Serverless 代理，用于将云端 `qq-companion-rs` 的请求低延迟转发至 Google `https://generativelanguage.googleapis.com/v1beta/decisions`（`gemini-decision-1`）。

---

## 1. 用途与路由

- **核心用途**：
  1. 跨区连通 Google Gemini Decisions API，承载群聊 **4 维读空气**、**3 维全语义意图路由**与 **0 输出 Token 多模态晒图门禁**；
  2. 在边缘侧集中托管 `GEMINI_API_KEY`，并通过 `PROXY_SECRET` 防止代理被未授权盗刷。
- **路由配置**（见 `vercel.json`）：
  - 部署区域：锁定东京 `regions: ["hnd1"]`，单次函数超时 `maxDuration: 15` 秒；
  - 路径重写：`GET / POST /v1beta/decisions` → `api/decisions.js`；
  - 响应头附带 `x-proxy-region`（正常应为 `hnd1`），方便排查是否落到东京节点。

---

## 2. 必需环境变量（Vercel Project Settings）

在 Vercel 控制台（`Settings -> Environment Variables`）或通过 CLI 配置以下两项：

| 变量名 | 是否必需 | 说明 |
|---|---|---|
| `GEMINI_API_KEY` | **必需** | Google AI Studio / Gemini API Key，由代理写入上游请求头 `x-goog-api-key`（若代理未配置则回退读取客户端透传的 `x-goog-api-key`，均缺失返回 `400 missing_gemini_api_key`） |
| `PROXY_SECRET` | **强烈建议必填** | 自定义高强度随机密钥；配置后代理强制校验请求头 `x-proxy-secret`，不匹配返回 `403 forbidden` |

对应 `qq-companion-rs` 生产 `.env` 配置：

```dotenv
JEV_GOOGLE_ENDPOINT=https://<your-vercel-domain>/v1beta/decisions
JEV_GOOGLE_PROXY_SECRET=<与 Vercel PROXY_SECRET 保持一致>
# GEMINI_API_KEY 已在 Vercel 托管，此处可留空
JEV_GOOGLE_API_KEY=
JEV_GOOGLE_MODEL=gemini-decision-1
```

> **自动降级**：`qq-companion-rs` 对本代理设置了 **3s 连接超时 / 7s 总超时**（见 `src/jev/`）。若代理不可达、超时或返回错误，服务会自动无感降级回阿里云百炼 SystemOne（`JEV_ENDPOINT`），不影响正常聊天。

---

## 3. 健康检查

向代理发起 `GET /v1beta/decisions`（无需密钥，仅返回运行状态与区域，不调用上游 Google）：

```bash
curl -fsS https://<your-vercel-domain>/v1beta/decisions
```

预期返回 `200 OK`：

```json
{
  "status": "ok",
  "region": "hnd1",
  "target": "generativelanguage.googleapis.com/v1beta/decisions"
}
```

---

## 4. 部署命令

在 `gemini-proxy/` 目录下使用 Vercel CLI 发布：

```bash
cd gemini-proxy

# 首次部署：登录并关联 Vercel 项目
vercel login
vercel link

# 写入生产环境变量（交互输入，避免命令行历史留痕）
vercel env add GEMINI_API_KEY production
vercel env add PROXY_SECRET production

# 部署到生产环境（自动按 vercel.json 锁区 hnd1）
vercel --prod
```

---

## 5. 请求体体积与多模态图片限制

- **Vercel 平台硬限制**：Vercel Serverless Functions 请求体上限为 **4.5 MB**，超限将直接返回 `413 Payload Too Large`。
- **客户端侧对齐护栏**（见 `src/jev.rs` `extract_google_image_part` 与 `build_google_multimodal_input`）：
  - 仅允许静态图片格式：`image/jpeg`、`image/png`、`image/webp`（自动跳过 GIF 与表情包）；
  - **单图原始大小限制 `<= 2.4 MB`**（`2,400,000` 字节，Base64 编码后约 `3.2 MB`）；
  - **单次多模态门禁最多附带 2 张图且总原始字节 `<= 2.6 MB`**（Base64 约 `3.5 MB` + JSON 上下文，安全留足余量在 4.5 MB 以内）；
  - 若群友所发图片超过限制或不含合法静态图，网桥会自动降级为纯文本状态送检，不会触发代理 413 报错。
