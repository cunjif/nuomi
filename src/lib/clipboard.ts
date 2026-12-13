/**
 * Clipboard helpers shared by the editor context menus. Reading is
 * best-effort: WebViews may deny the async Clipboard API, in which case the
 * caller disables "Paste" and users fall back to Ctrl+V / Cmd+V.
 */
export async function readClipboardText(): Promise<string | null> {
  try {
    if (typeof navigator === "undefined" || navigator.clipboard?.readText === undefined) {
      return null;
    }
    return await navigator.clipboard.readText();
  } catch {
    return null;
  }
}

/** Fire-and-forget write; clipboard failures are non-fatal (path copy etc.). */
export function writeClipboardText(text: string): void {
  try {
    void navigator.clipboard?.writeText(text).catch(() => {
      // Clipboard unavailable — the action is still a no-op instead of a crash.
    });
  } catch {
    // Clipboard API missing (older WebView / jsdom) — ignore.
  }
}
