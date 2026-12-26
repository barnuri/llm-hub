export interface Vendor {
  /** File name under `assets/vendor-icons/`. */
  readonly icon: string;
  readonly title: string;
}

/** First match wins, so derivatives come before their base model (Nemotron and Tülu before Llama). */
const RULES: readonly (readonly [RegExp, string, string])[] = [
  [/nemotron|nvidia|minitron|aceinstruct|acemath|hymba/, "nvidia", "NVIDIA"],
  [/deepseek/, "deepseek", "DeepSeek"],
  [/tulu|olmo|molmo/, "ai2", "Ai2"],
  [/hermes|nous-?research/, "nousresearch", "Nous Research"],
  [/claude|\b(opus|sonnet|haiku)\b/, "claude", "Claude"],
  [/gpt4all/, "", ""],
  [/gpt|codex|openai|davinci|\bo[134]\b/, "openai", "OpenAI"],
  [/gemma/, "gemma", "Gemma"],
  [/gemini|palm-|\b(flan|m?t5|umt5)\b|google/, "gemini", "Google"],
  [/qwen|\bqwq\b/, "qwen", "Qwen"],
  [/mi[sn]tral|mixtral|devstral|codestral|magistral/, "mistral", "Mistral"],
  [/llama|\bmeta\b|\bmuse-/, "meta", "Meta"],
  [/chatglm|\bglm|zhipu|\bz-?ai\b/, "zhipu", "Zhipu (Z.ai)"],
  [/kimi|moonshot/, "kimi", "Moonshot AI"],
  [/grok|\bx-?ai\b/, "grok", "xAI"],
  [/\bphi-?\d|microsoft|\borca-|wizardlm/, "microsoft", "Microsoft"],
  [/minimax/, "minimax", "MiniMax"],
  [/cohere|command|c4ai|\baya-/, "cohere", "Cohere"],
  [/granite|\bibm\b/, "ibm", "IBM"],
  [/amazon|\bnova-/, "nova", "Amazon"],
  [/jamba|\bai21/, "ai21", "AI21 Labs"],
  [/hunyuan|\bhy3\b|tencent/, "hunyuan", "Tencent"],
  [/doubao|\bdola\b|bytedance/, "bytedance", "ByteDance"],
  [/ernie|baidu/, "wenxin", "Baidu"],
  [/\bstep-|stepfun/, "stepfun", "StepFun"],
  [/\bmimo\b|xiaomi/, "xiaomimimo", "Xiaomi"],
  [/\byi-|01-ai/, "yi", "01.AI"],
  [/falcon|\btii/, "tii", "TII"],
  [/dbrx|dolly|databricks|\bmpt-/, "dbrx", "Databricks"],
  [/snowflake|arctic/, "snowflake", "Snowflake"],
  [/solar|upstage/, "upstage", "Upstage"],
  [/internlm/, "internlm", "InternLM"],
  [/longcat/, "longcat", "Meituan LongCat"],
  [/\b(ling|ring)-|inclusionai/, "ling", "inclusionAI"],
  [/mercury|inception/, "inception", "Inception"],
  [/trinity|arcee/, "arcee", "Arcee AI"],
  [/smollm|huggingface/, "huggingface", "Hugging Face"],
  [/stablelm|stabilityai/, "stability", "Stability AI"],
  [/\blfm\d|liquid/, "liquid", "Liquid AI"],
  [/rwkv/, "rwkv", "RWKV"],
  [/reka/, "reka", "Reka"],
];

/** The model family's vendor, or null when the id names none. Segments are tried from the model name outwards. */
export function modelVendor(id: string): Vendor | null {
  for (const segment of id.toLowerCase().split("/").reverse()) {
    // `_` counts as a word character, so turn it into a separator before the `\b` rules run.
    // Runner names such as llama-swap or ollama are not the model's family.
    const name = segment.replaceAll("_", "-").replace(/ollama|llama-?(swap|cpp|\.cpp|server)/g, "");
    const rule = RULES.find(([pattern]) => pattern.test(name));
    if (rule) {
      return rule[1] ? { icon: rule[1], title: rule[2] } : null;
    }
  }
  return null;
}
