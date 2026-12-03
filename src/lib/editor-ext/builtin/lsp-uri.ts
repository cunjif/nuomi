/**
 * File-URI helpers for the LSP bridge.
 *
 * Monaco's `path` prop yields workspace-relative model URIs
 * (`file:///src/foo.ts`) because tabs are keyed by relative paths, while a
 * language server keys every document by an absolute file URI under the
 * workspace root. Sending the relative form makes each document look like it
 * lives outside the project — servers then answer hover/definition with
 * nothing. All LSP traffic therefore converts through these helpers.
 *
 * External library documents (site-packages / GOROOT / cargo registry …) are
 * the one exception: their model URI is already absolute. They are registered
 * with `registerExternalModelPath` before the model is created, so
 * `absoluteDocUri` can pass them through instead of re-basing them onto the
 * workspace root (on POSIX an absolute path is otherwise indistinguishable
 * from a workspace-relative one).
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

/**
 * True for a URI with an explicit scheme (`jdt://`, `file://`, `untitled:`).
 * Windows drive paths (`C:/`) are *not* URIs despite the colon.
 */
export function isSchemeUri(value: string): boolean {
  return /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(value);
}

/**
 * Monaco model URI for an external tab target: scheme URIs (jdt:// virtual
 * class sources) stay verbatim; filesystem paths go through the canonical
 * encoder.
 */
export function modelUriForExternalPath(pathOrUri: string): string {
  return isSchemeUri(pathOrUri) ? pathOrUri : lspFileUri(pathOrUri);
}

/** Absolute root + workspace-relative path → absolute doc URI. */
export function lspDocUri(root: string, relativePath: string): string {
  const base = root.replace(/[\\/]+$/, "");
  return lspFileUri(`${base}/${relativePath.replaceAll("\\", "/")}`);
}

/** Decoded filesystem path behind a `file:` model URI (null otherwise). */
export function modelUriFsPath(modelUri: string): string | null {
  const match = /^file:\/\/(.*)$/i.exec(modelUri);
  if (match === null) return null;
  let raw = match[1] ?? "";
  try {
    raw = decodeURIComponent(raw);
  } catch {
    // Malformed escape: keep the raw form rather than dropping the document.
  }
  raw = raw.replace(/^localhost\//i, "/");
  // `file:///C:/x` → `/C:/x`; strip the synthetic leading slash so the
  // path matches what the OS / IPC layer uses.
  if (/^\/[A-Za-z]:[\\/]/.test(raw)) return raw.slice(1);
  return raw === "" ? null : raw;
}

/**
 * Workspace-relative path carried by a Monaco model URI
 * (`file:///src/foo.ts` → `src/foo.ts`). Null for non-file schemes.
 */
export function modelUriRelativePath(modelUri: string): string | null {
  const match = /^file:\/\/(.*)$/i.exec(modelUri);
  if (match === null) return null;
  let raw = match[1] ?? "";
  try {
    raw = decodeURIComponent(raw);
  } catch {
    // Malformed escape: keep the raw form rather than dropping the document.
  }
  return raw.replace(/^\/+/, "");
}

// --- external library model registry -----------------------------------------

/**
 * Absolute paths whose Monaco models live outside the workspace. Registered
 * before the model is created (opener / peek preloader) and consulted by
 * `absoluteDocUri` to distinguish "absolute library file" from a
 * workspace-relative model path on POSIX.
 */
const externalModelPaths = new Set<string>();

/** Windows paths are case-insensitive; POSIX paths are not. */
function normalizeFsPath(path: string): string {
  let next = path.replaceAll("\\", "/");
  if (/^\/[A-Za-z]:[\\/]/.test(next)) next = next.slice(1);
  if (/^[A-Za-z]:[\\/]/.test(next)) return next.toLowerCase();
  return next;
}

/** Marks `absPath` as an external document (idempotent). */
export function registerExternalModelPath(absPath: string): void {
  externalModelPaths.add(normalizeFsPath(absPath));
}

/** Drops an external document marker (LRU eviction / workspace reset). */
export function unregisterExternalModelPath(absPath: string): void {
  externalModelPaths.delete(normalizeFsPath(absPath));
}

/** True when `absPath` was registered as an external library document. */
export function isExternalModelPath(absPath: string): boolean {
  return externalModelPaths.has(normalizeFsPath(absPath));
}

/** Test-only: clear the registry between cases. */
export function resetExternalModelPathsForTest(): void {
  externalModelPaths.clear();
}

/**
 * Model URI (workspace-relative) → absolute doc URI under `root`. External
 * library model URIs (registered) and non-file schemes pass through
 * unchanged; absolute drive-letter paths keep their existing passthrough.
 */
export function absoluteDocUri(root: string, modelUri: string): string {
  const fsPath = modelUriFsPath(modelUri);
  if (fsPath !== null && isExternalModelPath(fsPath)) return modelUri;
  const relative = modelUriRelativePath(modelUri);
  if (relative === null || relative === "") return modelUri;
  if (/^[A-Za-z]:[\\/]/.test(relative)) return modelUri; // already absolute
  return lspDocUri(root, relative);
}
