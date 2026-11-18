/**
 * Builtin symbol-outline extension: regex-based extraction of functions,
 * classes, structs and markdown headings per language, feeding the editor's
 * side outline panel and the hover-docs extension.
 *
 * The SymbolProvider interface is LSP-shaped on purpose — a tree-sitter or
 * real LSP backend can replace this provider as a same-interface plugin
 * (registerOutline) without any consumer change.
 */
import type { DocumentSymbol, EditorExtContext, EditorFileRef, SymbolProvider } from "../types";

export const EXT_ID = "builtin.outline-symbols";

interface Rule {
  kind: string;
  detail?: string;
  re: RegExp;
}

/** Per-language regex rules. Groups: 1 = name. Languages are Monaco ids. */
const C_LIKE_RULES: Rule[] = [
  // Conservative function-definition shape only: a return type word before
  // the name rules out `if (` / `while (` / `for (`; `;` excludes prototypes.
  // `::` allowed for out-of-class C++ method definitions.
  { kind: "function", re: /^\s*(?:[\w*&]+\s+)+\*?&?([\w:]+)\s*\([^;{}]*\)\s*\{/ },
  { kind: "struct", re: /^\s*(?:typedef\s+)?struct\s+(\w+)/ },
];

const RULES: Record<string, Rule[]> = {
  javascript: [
    { kind: "function", re: /^\s*(?:export\s+)?(?:async\s+)?function\s+(\w+)/ },
    { kind: "class", re: /^\s*(?:export\s+)?class\s+(\w+)/ },
    { kind: "function", re: /^\s*(?:export\s+)?(?:const|let|var)\s+(\w+)\s*=\s*(?:async\s*)?\(/ },
    { kind: "function", re: /^\s*(?:export\s+)?(?:const|let|var)\s+(\w+)\s*=\s*(?:async\s*)?[\w$]+\s*=>/ },
  ],
  typescript: [
    { kind: "function", re: /^\s*(?:export\s+)?(?:async\s+)?function\s+(\w+)/ },
    { kind: "class", re: /^\s*(?:export\s+)?(?:abstract\s+)?class\s+(\w+)/ },
    { kind: "interface", re: /^\s*(?:export\s+)?interface\s+(\w+)/ },
    { kind: "type", re: /^\s*(?:export\s+)?type\s+(\w+)\s*=/ },
    { kind: "function", re: /^\s*(?:export\s+)?(?:const|let|var)\s+(\w+)\s*=\s*(?:async\s*)?\(/ },
    { kind: "function", re: /^\s*(?:export\s+)?(?:const|let|var)\s+(\w+)\s*=\s*(?:async\s*)?[\w$]+\s*=>/ },
  ],
  rust: [
    { kind: "function", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)/ },
    { kind: "struct", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+(\w+)/ },
    { kind: "enum", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+(\w+)/ },
    { kind: "trait", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?trait\s+(\w+)/ },
    { kind: "impl", re: /^\s*impl(?:<[^>]*>)?\s+(?:\w+\s+for\s+)?(\w+)/ },
  ],
  python: [
    { kind: "function", re: /^\s*(?:async\s+)?def\s+(\w+)/ },
    { kind: "class", re: /^\s*class\s+(\w+)/ },
  ],
  // Java: modifiers before the keyword, method/constructor declarations with
  // a body. The method rule requires a return type (so `if (` / `while (`/
  // bare statements never match); the constructor rule requires a
  // capitalized name (Java convention) for the same reason.
  java: [
    { kind: "class", re: /^\s*(?:(?:public|protected|private|abstract|final|sealed|non-sealed|static)\s+)*class\s+(\w+)/ },
    { kind: "interface", re: /^\s*(?:(?:public|protected|private|sealed|non-sealed)\s+)*interface\s+(\w+)/ },
    { kind: "enum", re: /^\s*(?:(?:public|protected|private)\s+)*enum\s+(\w+)/ },
    { kind: "class", re: /^\s*(?:(?:public|protected|private|final|sealed|non-sealed)\s+)*record\s+(\w+)/ },
    {
      kind: "method",
      re: /^\s*(?!return\b|new\b|throw\b|else\b)(?:(?:public|protected|private|static|final|abstract|synchronized|native|default|strictfp)\s+)*(?:<[^<>]+>\s*)?[\w$][\w$<>\[\],\s.?]*?\s+(\w+)\s*\([^;{}]*\)\s*(?:throws\s+[\w$,.\s]+)?\s*\{/,
    },
    { kind: "method", re: /^\s*(?:(?:public|protected|private)\s+)?[A-Z]\w*\s*\([^;{}]*\)\s*(?:throws\s+[\w$,.\s]+)?\s*\{/ },
  ],
  go: [
    { kind: "function", re: /^\s*func\s+(?:\([^)]*\)\s*)?(\w+)/ },
    { kind: "struct", re: /^\s*type\s+(\w+)\s+struct\s*\{/ },
    { kind: "interface", re: /^\s*type\s+(\w+)\s+interface\s*\{/ },
  ],
  // C/C++ share the conservative C-like rules.
  c: C_LIKE_RULES,
  cpp: C_LIKE_RULES,
  markdown: [{ kind: "heading", re: /^(#{1,6})\s+(.*)$/ }],
};

const FALLBACK_RULES: Rule[] = [
  { kind: "function", re: /^\s*(?:export\s+)?(?:async\s+)?function\s+(\w+)/ },
  { kind: "class", re: /^\s*(?:export\s+)?class\s+(\w+)/ },
  { kind: "function", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)/ },
  { kind: "struct", re: /^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+(\w+)/ },
  { kind: "function", re: /^\s*def\s+(\w+)/ },
  { kind: "class", re: /^\s*class\s+(\w+)/ },
];

/** Pure extraction — also the unit under test (outline-symbols.test). */
export function extractSymbols(language: string, content: string): DocumentSymbol[] {
  const rules = RULES[language] ?? FALLBACK_RULES;
  const symbols: DocumentSymbol[] = [];
  const lines = content.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (line === undefined) continue;
    for (const rule of rules) {
      const m = rule.re.exec(line);
      if (!m) continue;
      // Markdown headings capture the level in group 1 and the title in 2;
      // every other rule captures the symbol name in group 1.
      const isHeading = rule.kind === "heading";
      const name = (isHeading ? m[2] ?? "" : m[1] ?? "").trim();
      if (name.length === 0) break;
      symbols.push({
        name,
        kind: rule.kind,
        detail: isHeading ? `h${m[1]?.length ?? 1}` : undefined,
        range: {
          start: { line: i, character: 0 },
          end: { line: i, character: line.length },
        },
        selectionRange: {
          start: { line: i, character: 0 },
          end: { line: i, character: line.length },
        },
      });
      break;
    }
  }
  return symbols;
}

/** Group hits by file preserving first-seen order (exported for tests:
 * the NavPanel's primary structure is per-file grouping). */
export function groupByPath<T extends { path: string }>(hits: T[]): Array<{ path: string; items: T[] }> {
  const order: string[] = [];
  const groups = new Map<string, T[]>();
  for (const hit of hits) {
    const existing = groups.get(hit.path);
    if (existing === undefined) {
      order.push(hit.path);
      groups.set(hit.path, [hit]);
    } else {
      existing.push(hit);
    }
  }
  return order.map((path) => ({ path, items: groups.get(path) ?? [] }));
}

const provider: SymbolProvider = {
  id: "builtin.regex.symbols",
  languages: ["*"],
  provideSymbols(doc: EditorFileRef): DocumentSymbol[] {
    return extractSymbols(doc.language, doc.content);
  },
};

// --- LSP outline bridge (ADR-0032 R3) -----------------------------------------

/** LSP SymbolKind number → the coarse kind string the outline panel renders. */
export function lspSymbolKindToCoarse(kind: number): string {
  const coarse: Record<number, string> = {
    1: "file",
    2: "module",
    3: "namespace",
    4: "package",
    5: "class",
    6: "method",
    7: "property",
    8: "field",
    9: "method",
    10: "enum",
    11: "interface",
    12: "function",
    13: "variable",
    14: "const",
    20: "key",
    22: "enumMember",
    23: "struct",
    24: "event",
    26: "typeParam",
  };
  return coarse[kind] ?? "symbol";
}

/** Range containment for the selectionRange sanity check. */
function rangeContains(
  outer: { start: { line: number; character: number }; end: { line: number; character: number } },
  inner: { start: { line: number; character: number }; end: { line: number; character: number } },
): boolean {
  const outerStart = outer.start.line * 100_000 + outer.start.character;
  const outerEnd = outer.end.line * 100_000 + outer.end.character;
  const innerStart = inner.start.line * 100_000 + inner.start.character;
  const innerEnd = inner.end.line * 100_000 + inner.end.character;
  return outerStart <= innerStart && innerEnd <= outerEnd;
}

/**
 * Flattens the hierarchical LSP documentSymbol tree (DocSymbolDto items) into
 * the outline panel's flat DocumentSymbol list. `selectionRange` must be
 * contained in `range` — servers that emit inverted ranges fall back to
 * `range` (design §D12). `children` recurse breadth-first.
 */
export function lspDocSymbolsToOutline(
  items: Array<{
    name: string;
    kind: number;
    range: { start: { line: number; character: number }; end: { line: number; character: number } };
    selectionRange: { start: { line: number; character: number }; end: { line: number; character: number } };
    detail?: string | null;
    children: Array<unknown>;
  }>,
): DocumentSymbol[] {
  const out: DocumentSymbol[] = [];
  for (const item of items) {
    const selectionRange = rangeContains(item.range, item.selectionRange) ? item.selectionRange : item.range;
    out.push({
      name: item.name,
      kind: lspSymbolKindToCoarse(item.kind),
      detail: item.detail ?? undefined,
      range: item.range,
      selectionRange,
    });
    out.push(...lspDocSymbolsToOutline(item.children as Parameters<typeof lspDocSymbolsToOutline>[0]));
  }
  return out;
}

/** Exported for tests: the registered provider is exactly this one. */
export function regexSymbolProvider(): SymbolProvider {
  return provider;
}

export const outlineSymbolsExtension = {
  id: EXT_ID,
  titleI18nKey: "editor.ext.outlineSymbols",
  contribute(ctx: EditorExtContext): void {
    ctx.registerOutline(provider);
    ctx.reportCapability("symbols");
  },
} as const;
