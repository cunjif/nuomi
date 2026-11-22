/**
 * File-URI helpers for the LSP bridge.
 *
 * Monaco's `path` prop yields workspace-relative model URIs
 * (`file:///src/foo.ts`) because tabs are keyed by relative paths, while a
 * language server keys every document by an absolute file URI under the
 * workspace root. Sending the relative form makes each document look like it
 * lives outside the project — servers then answer hover/definition with
 * nothing. All LSP traffic therefore converts through these helpers.
 */

/** Percent-encode one path segment, keeping the Windows drive colon readable. */
function encodeSegment(segment: string): string {
  return encodeURIComponent(segment).replace(/%3A/gi, ":");
}

/** Absolute filesystem path → canonical `file:` URI (encoded, `/` preserved). */
export function lspFileUri(absPath: string): string {
  const normalized = absPath.replaceAll("\\", "/");
  const rooted = normalized.startsWith("/") ? normalized : `/${normalized}`;
  return `file://${rooted.split("/").map(encodeSegment).join("/")}`;
}

/** Absolute root + workspace-relative path → absolute doc URI. */
export function lspDocUri(root: string, relativePath: string): string {
  const base = root.replace(/[\\/]+$/, "");
  return lspFileUri(`${base}/${relativePath.replaceAll("\\", "/")}`);
}

/**
 * Workspace-relative path carried by a Monaco model URI
 * (`file:///src/foo.ts` → `src/foo.ts`). Null for non-file schemes.
 */
export function modelUriRelativePath(modelUri: string): string | null {
  const match = /^file:\/\/\/(.*)$/i.exec(modelUri);
  if (match === null) return null;
  let raw = match[1] ?? "";
  try {
    raw = decodeURIComponent(raw);
  } catch {
    // Malformed escape: keep the raw form rather than dropping the document.
  }
  return raw.replace(/^\/+/, "");
}

/**
 * Model URI (workspace-relative) → absolute doc URI under `root`. Absolute
 * inputs (drive-letter paths or non-file schemes) pass through unchanged so
 * this is safe for virtual documents too.
 */
export function absoluteDocUri(root: string, modelUri: string): string {
  const relative = modelUriRelativePath(modelUri);
  if (relative === null || relative === "") return modelUri;
  if (/^[A-Za-z]:[\\/]/.test(relative)) return modelUri; // already absolute
  return lspDocUri(root, relative);
}