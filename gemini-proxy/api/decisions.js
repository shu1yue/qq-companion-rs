export default async function handler(req, res) {
  const region = process.env.VERCEL_REGION || "unknown";

  if (req.method === "GET") {
    return res.status(200).json({
      status: "ok",
      region,
      target: "generativelanguage.googleapis.com/v1beta/decisions",
    });
  }

  if (req.method !== "POST") {
    return res.status(405).json({ error: "method_not_allowed" });
  }

  const expectedSecret = (process.env.PROXY_SECRET || "").trim();
  if (expectedSecret) {
    const gotSecret = String(req.headers["x-proxy-secret"] || "").trim();
    if (gotSecret !== expectedSecret) {
      return res.status(403).json({ error: "forbidden" });
    }
  }

  const apiKey = (
    process.env.GEMINI_API_KEY ||
    String(req.headers["x-goog-api-key"] || "")
  ).trim();
  if (!apiKey) {
    return res.status(400).json({ error: "missing_gemini_api_key" });
  }

  try {
    const bodyStr =
      typeof req.body === "string" ? req.body : JSON.stringify(req.body ?? {});

    const upstream = await fetch(
      "https://generativelanguage.googleapis.com/v1beta/decisions",
      {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-goog-api-key": apiKey,
        },
        body: bodyStr,
      }
    );

    const text = await upstream.text();
    res.setHeader(
      "Content-Type",
      upstream.headers.get("content-type") || "application/json"
    );
    res.setHeader("x-proxy-region", region);
    return res.status(upstream.status).send(text);
  } catch (err) {
    return res.status(502).json({
      error: "upstream_fetch_failed",
      region,
      detail: String(err && err.message ? err.message : err),
    });
  }
}
