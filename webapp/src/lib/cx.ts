export function cx(
  ...classes: ReadonlyArray<string | false | null | undefined>
): string {
  return classes.filter((item): item is string => Boolean(item)).join(" ");
}
