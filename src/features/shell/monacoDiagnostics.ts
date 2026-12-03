/**
 * Diagnostics policy for the bundled Monaco language services (ADR-0041).
 *
 * Diagnostics come from the language plugins' LSP servers, never from
 * Monaco. The bundled TypeScript/JSON/CSS/HTML services run without project
 * context: they see no tsconfig, no node_modules, no JSON schema store and
 * no workspace files. On real project sources they paint false red errors —
 * "Cannot find module 'react'", "Cannot use JSX unless the '--jsx' flag is
 * provided", JSONC comments/trailing commas, CSS vendor extensions — that
 * do not disappear when the language plugin is installed and that duplicate
 * the server's real diagnostics.
 *
 * Tokenization, completion and hover stay enabled; only validation is off.
 * A language with no installed server simply has no squiggles, which is
 * preferable to a guaranteed wall of false positives.
 *
 * Kept in its own module (no worker / loader imports) so the policy is
 * unit-testable without booting the editor.
 */
import type * as Monaco from "monaco-editor";

export function disableMonacoBuiltinDiagnostics(monaco: typeof Monaco): void {
  const tsDiagnostics = {
    noSemanticValidation: true,
    noSyntaxValidation: true,
    noSuggestionDiagnostics: true,
  };
  monaco.typescript.typescriptDefaults.setDiagnosticsOptions(tsDiagnostics);
  monaco.typescript.javascriptDefaults.setDiagnosticsOptions(tsDiagnostics);

  // JSONC (tsconfig.json / .vscode/*.json) is valid input for this editor and
  // the JSON language server owns its diagnostics.
  monaco.json.jsonDefaults.setDiagnosticsOptions({ validate: false });

  for (const defaults of [
    monaco.css.cssDefaults,
    monaco.css.scssDefaults,
    monaco.css.lessDefaults,
  ]) {
    defaults.setOptions({ validate: false });
  }

  for (const defaults of [
    monaco.html.htmlDefaults,
    monaco.html.handlebarDefaults,
    monaco.html.razorDefaults,
  ]) {
    defaults.setModeConfiguration({
      ...defaults.modeConfiguration,
      diagnostics: false,
    });
  }
}
