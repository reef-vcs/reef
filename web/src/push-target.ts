// Where a notification's tap goes (R3.40): the message's URL only when it is
// this origin's, else the start page. A push is a stranger's bytes until this
// check.
export function target(requested: unknown, origin: string): string {
  if (typeof requested !== "string") return `${origin}/`;
  try {
    const url = new URL(requested, origin);
    return url.origin === origin ? url.href : `${origin}/`;
  } catch {
    return `${origin}/`;
  }
}
