const KEPT_SCHEMES =
  /^(?:https?:\/\/|about:|data:|file:|(?:chrome-extension|chrome|edge):\/\/)/i;

export function normalizeUrl(input: string): string {
  const trimmed = input.trim();
  return KEPT_SCHEMES.test(trimmed) ? trimmed : `https://${trimmed}`;
}
