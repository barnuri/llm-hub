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
