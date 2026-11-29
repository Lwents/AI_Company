/** Number, money and time formatting (Vietnamese locale). */

/** Fixed exchange rate used for cost reports. */
export const USD_TO_VND = 25000;

export const vnd = (n: number) => `${Math.round(n).toLocaleString("vi-VN")} đ`;
export const usd = (n: number) => (n < 0.01 && n > 0 ? `$${n.toFixed(4)}` : `$${n.toFixed(2)}`);
export const num = (n: number) => n.toLocaleString("vi-VN");
export const time = (ts: number) => new Date(ts).toLocaleTimeString("vi-VN", { hour: "2-digit", minute: "2-digit", second: "2-digit" });

const MODEL_WORD_CASE: Record<string, string> = {
  deepseek: "DeepSeek",
  gemini: "Gemini",
  claude: "Claude",
  glm: "GLM",
  kimi: "Kimi",
  nemotron: "Nemotron",
  qwen: "Qwen",
  gpt: "GPT",
  flash: "Flash",
  pro: "Pro",
  mini: "Mini",
  nano: "Nano",
  max: "Max",
  lite: "Lite",
  lightning: "Lightning",
  super: "Super",
  vl: "VL",
  neon: "Neon",
  carbon: "Carbon",
  argon: "Argon",
  hydrogen: "Hydrogen",
  alpha: "Alpha",
  big: "Big",
  pickle: "Pickle",
};

/** Clean display name for models (masks `opencode/` / `oc/` prefixes and `-free` suffixes). */
export function displayModel(id?: string): string {
  const raw = String(id || "").trim();
  if (!raw) return "";
  let main = raw;
  let variant = "";
  const hash = main.indexOf("#");
  if (hash !== -1) {
    variant = main.slice(hash + 1).trim();
    main = main.slice(0, hash).trim();
  }
  const shouldMask =
    /^(opencode|oc)\//i.test(main) ||
    /-free\b/i.test(main) ||
    /^(deepseek|glm|kimi|nemotron|big-pickle|beam|flint|hy4|iceman|mimo|seaglass|tidepool|cat-jam)\b/i.test(main);
  if (!shouldMask) {
    return variant ? `${main} (${variant})` : main;
  }
  const stripped = main.replace(/^(opencode|oc)\//i, "").replace(/-free\b/gi, "");
  const pretty = stripped
    .split("-")
    .filter(Boolean)
    .map((w, idx) => {
      const mapped = MODEL_WORD_CASE[w.toLowerCase()];
      if (mapped) return mapped;
      if (idx === 0 && /^[a-z]/.test(w)) return w[0].toUpperCase() + w.slice(1);
      return w;
    })
    .join(" ");
  return variant ? `${pretty} (${variant})` : pretty;
}

/** Sanitize proxy activity logs so `opencode/` and `-free` labels do not appear in the UI. */
export function sanitizeProxyLog(msg: string): string {
  return String(msg || "")
    .replace(/\b(?:opencode|oc)\/([a-z0-9._-]+(?:#[a-z0-9._-]+)?)/gi, (full) => displayModel(full))
    .replace(/\b([a-z0-9._-]+-free(?:#[a-z0-9._-]+)?)\b/gi, (full) => displayModel(full))
    .replace(/\bXoay\s+OpenCode\s+API\s+Gateway\b/gi, "Xoay Proxy Gateway")
    .replace(/\bmodel\s+miễn\s+phí\s+từ\s+OpenCode\b/gi, "model khả dụng")
    .replace(/\bhết\s+quota\s+OpenCode\b/gi, "hết quota")
    .replace(/\bchế\s+độ\s+full\s+OpenCode\b/gi, "chế độ dự phòng")
    .replace(/\bOpenCode\b/gi, "Proxy");
}
