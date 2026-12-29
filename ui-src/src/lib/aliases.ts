import type { HubModel } from "./types";

const NAME_PATTERN = /^[A-Za-z0-9._-]+$/;
const NAME_MAX_LENGTH = 64;

/** Why `name` cannot be saved as an alias, or `null` when it can. Mirrors the hub's name rule. */
export function aliasNameProblem(name: string): string | null {
  if (name.trim() === "") {
    return "Enter an alias name.";
  }
  if (name.length > NAME_MAX_LENGTH) {
    return `Use at most ${NAME_MAX_LENGTH} characters.`;
  }
  if (!NAME_PATTERN.test(name)) {
    return "Use only letters, digits, dot, underscore or dash.";
  }
  return null;
}

/** The entries that are real models. Screens that read `<profile>/<model>` ids take only these. */
export function withoutAliases(entries: readonly HubModel[]): readonly HubModel[] {
  return entries.filter((entry) => !entry.llm_hub_alias);
}
