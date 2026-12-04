/**
 * Turn anything thrown/rejected into a human-readable string.
 *
 * Tauri's `invoke` rejects with a plain serialized object (e.g. `{message}`,
 * `{code, message}` or `{error}`), not necessarily an `Error`, so the usual
 * `error instanceof Error ? error.message : String(error)` renders
 * "[object Object]".
 *
 * Order: `Error.message`; a string as-is; `message` when it is a string; else
 * `error` when it is a string or carries a string `message`; else a JSON dump;
 * finally `String()`. Never throws.
 */
export function errorText(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  if (error !== null && typeof error === "object") {
    const record = error as { message?: unknown; error?: unknown };
    if (typeof record.message === "string" && record.message) return record.message;
    if (typeof record.error === "string" && record.error) return record.error;
    if (record.error !== null && typeof record.error === "object") {
      const nested = (record.error as { message?: unknown }).message;
      if (typeof nested === "string" && nested) return nested;
    }
    try {
      const json = JSON.stringify(error);
      if (json) return json;
    } catch {
      // Circular or otherwise unserializable: fall through to String().
    }
  }
  return String(error);
}
