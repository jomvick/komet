export function uuid(): string {
  // RFC 4122 v4 without crypto.getRandomValues (Hermes-safe).
  return "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
    const r = (Math.random() * 16) | 0;
    const v = c === "x" ? r : (r & 0x3) | 0x8;
    return v.toString(16);
  });
}

export function relativeTime(iso: string | number | null | undefined): string {
  if (iso == null) return "";
  const ms = typeof iso === "number" ? iso : Date.parse(iso);
  if (Number.isNaN(ms)) return "";
  const diff = Date.now() - ms;
  const min = Math.floor(diff / 60_000);
  if (min < 1) return "now";
  if (min < 60) return `${min}m`;
  const h = Math.floor(min / 60);
  if (h < 24) return `${h}h`;
  const d = Math.floor(h / 24);
  if (d < 7) return `${d}d`;
  return new Date(ms).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

export function spaceDisplayName(space: { name?: string | null; path: string } | undefined): string {
  if (!space) return "No project";
  const name = space.name?.trim();
  if (name) return name;
  const trimmed = space.path.replace(/[\\/]+$/, "");
  const base = trimmed.split(/[\\/]/).pop();
  return base || space.path;
}
