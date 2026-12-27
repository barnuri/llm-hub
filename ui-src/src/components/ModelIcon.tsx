import { modelVendor } from "../lib/modelVendor";
import "./ModelIcon.css";

const FILES = import.meta.glob<string>("../assets/vendor-icons/*.svg", { eager: true, query: "?url", import: "default" });

/** Single-color marks follow the text color, so both themes can read them. */
const MONO = new Set([
  "openai", "meta", "qwen", "kimi", "grok", "cohere", "longcat", "ai21", "ibm", "wenxin", "xiaomimimo", "yi",
  "inception", "internlm", "arcee", "nousresearch", "liquid", "rwkv", "reka",
]);

/** The vendor mark of a model id. Decorative: the id next to it already names the model. */
export function ModelIcon({ id }: { readonly id: string }) {
  const vendor = modelVendor(id);
  const url = vendor ? FILES[`../assets/vendor-icons/${vendor.icon}.svg`] : undefined;
  if (!vendor || !url) {
    return (
      <span className="model-icon model-icon-unknown" title="Unknown vendor" aria-hidden="true">
        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round">
          <path d="M8 1.8 13.4 5v6L8 14.2 2.6 11V5zM2.6 5 8 8.2 13.4 5M8 8.2v6" />
        </svg>
      </span>
    );
  }
  return (
    <span className="model-icon" title={vendor.title} aria-hidden="true">
      {MONO.has(vendor.icon) ? (
        <span className="model-icon-mono" style={{ maskImage: `url("${url}")` }} />
      ) : (
        <img src={url} alt="" />
      )}
    </span>
  );
}

/** A comma-separated run of model ids, each with its vendor mark. */
export function ModelList({ ids }: { readonly ids: readonly string[] }) {
  return ids.map((id, index) => (
    <span key={id}>
      {index > 0 ? ", " : null}
      <span className="model-inline">
        <ModelIcon id={id} />
        {id}
      </span>
    </span>
  ));
}
