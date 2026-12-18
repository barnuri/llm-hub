/** True when a `*` glob matches the whole id, with `*` standing for any run of characters. */
export function globMatches(glob, id) {
  const pattern = glob.split("*").map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join(".*");
  return new RegExp(`^${pattern}$`).test(id);
}
