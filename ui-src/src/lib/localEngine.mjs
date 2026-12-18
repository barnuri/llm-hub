export const LOCAL_ENGINE_OPTIONS = [
  { value: "llama", label: "llama" },
  { value: "mistralrs", label: "mistral.rs" },
];

export function engineBadgeLabel(engine) {
  return engine === "llama" ? "llama" : "mistral.rs";
}

export function localEngineRoute(profile, model) {
  return `/api/local/models/${encodeURIComponent(profile)}/${encodeURIComponent(model)}/engine`;
}

export function nextEngineSwitch(current, next) {
  if (next === current) {
    return null;
  }
  if (next === "llama" || next === "mistralrs") {
    return next;
  }
  return null;
}
