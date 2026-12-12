/**
 * TerminalView (ADR-0024 Part B): a single xterm.js terminal instance backed
 * by a Rust PTY (portable-pty). Creates the backend terminal on mount, pipes
 * stdin/stdout via IPC, and cleans up on unmount.
 *
 * Startup ordering matters: the PTY starts pumping the shell banner/prompt
 * immediately, so the `terminal-output` listener is registered **before**
 * `terminalCreate`. Chunks that arrive before the backend id is known are
 * buffered per id and replayed once the create call resolves — otherwise the
 * first screenful is silently dropped and the terminal looks stuck while
 * initialising.
 *
 * Keep-alive: the terminal area mounts every live terminal of the workspace
 * and hides the inactive ones with `visibility: hidden` (layout is preserved,
 * so xterm keeps a real viewport). This component therefore never unmounts on
 * a tab/directory switch — the PTY keeps running. `visible` only triggers a
 * re-fit so xterm's metrics are correct the moment the tab is shown.
 */
import type { ReactNode } from "react";
import { useEffect, useRef } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { listen } from "@tauri-apps/api/event";
import { ipc } from "../../lib/ipc/client";
import { monoFontStack } from "../../lib/theme/monoFont";
import "@xterm/xterm/css/xterm.css";

interface TerminalOutputEvent {
  id: string;
  data: string;
}

export function TerminalView({
  terminalId,
  cwd,
  initialCommand,
  visible = true,
  onBackendReady,
}: {
  terminalId: string;
  cwd?: string;
  initialCommand?: string;
  /** Whether this terminal is the visible one (keep-alive refit trigger). */
  visible?: boolean;
  /**
   * Reports the backend (PTY) id, the cwd the backend actually resolved
   * (it may fall back to $HOME) and how it was chosen.
   */
  onBackendReady?: (
    backendId: string,
    cwd: string,
    cwdSource: "workspace" | "home" | "explicit",
  ) => void;
}): ReactNode {
  const containerRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const backendIdRef = useRef<string | null>(null);
  // Kept in a ref so a new callback identity from the parent never re-creates
  // the PTY (which would drop the user's shell session).
  const onBackendReadyRef = useRef(onBackendReady);
  onBackendReadyRef.current = onBackendReady;

  useEffect(() => {
    if (!containerRef.current) return;
    const term = new Terminal({
      fontSize: 13,
      // xterm measures glyphs on a canvas: a var() reference is an invalid
      // font shorthand and renders with a fallback face. Read the concrete
      // stack from CSS instead (same constraint as Monaco, see monoFont.ts).
      fontFamily: monoFontStack(),
      cursorBlink: true,
      scrollback: 5000,
    });
    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(containerRef.current);
    fitAddon.fit();
    termRef.current = term;
    fitRef.current = fitAddon;

    let backendId: string | null = null;
    let unlistenFn: (() => void) | undefined;
    let disposed = false;
    // Output chunks that arrive before `terminalCreate` resolves, keyed by
    // backend id so concurrent terminals never cross-talk.
    const earlyChunks = new Map<string, string[]>();
    let live = false;

    void (async () => {
      try {
        // Register first: the shell may print its prompt before the create
        // round-trip completes.
        unlistenFn = await listen<TerminalOutputEvent>("terminal-output", (event) => {
          const { id, data } = event.payload;
          if (live) {
            if (id === backendId) term.write(data);
            return;
          }
          const buffered = earlyChunks.get(id);
          if (buffered) buffered.push(data);
          else earlyChunks.set(id, [data]);
        });

        const created = await ipc.terminalCreate(cwd);
        backendId = created.id;
        backendIdRef.current = backendId;
        if (disposed) {
          void ipc.terminalKill(backendId).catch(() => undefined);
          return;
        }
        onBackendReadyRef.current?.(backendId, created.cwd, created.cwd_source);

        // Wire stdin/resize BEFORE replaying buffered output. Windows ConPTY
        // emits `ESC[6n` (cursor position report) while starting the shell and
        // blocks until the terminal answers with `ESC[row;colR`; xterm emits
        // that answer through `onData`, so the subscription must exist before
        // the buffered query is written — otherwise the shell never reaches
        // its prompt and the terminal looks like it exited immediately.
        term.onData((data) => {
          if (backendId) void ipc.terminalWrite(backendId, data);
        });
        term.onResize(({ cols, rows }) => {
          if (backendId) void ipc.terminalResize(backendId, cols, rows);
        });

        // Replay anything the shell emitted during the create round-trip,
        // then switch to live filtering.
        live = true;
        const pending = earlyChunks.get(backendId);
        earlyChunks.clear();
        if (pending) for (const chunk of pending) term.write(chunk);

        // Push the size we fitted locally: the PTY starts at the 80x24
        // default and would otherwise wrap output at the wrong column.
        void ipc
          .terminalResize(backendId, term.cols, term.rows)
          .catch(() => undefined);
        // Execute initial command if provided (e.g. from run/build button).
        if (initialCommand) {
          void ipc.terminalWrite(backendId, initialCommand + "\r").catch(() => undefined);
        }
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        term.writeln(`\x1b[31mFailed to start terminal: ${message}\x1b[0m`);
      }
    })();

    // Handle container resize via ResizeObserver.
    const ro = new ResizeObserver(() => {
      try {
        fitAddon.fit();
      } catch {
        // Terminal not ready yet — ignore.
      }
    });
    ro.observe(containerRef.current);

    return () => {
      disposed = true;
      ro.disconnect();
      unlistenFn?.();
      if (backendId) void ipc.terminalKill(backendId).catch(() => undefined);
      backendIdRef.current = null;
      fitRef.current = null;
      term.dispose();
      termRef.current = null;
    };
  }, [terminalId, cwd, initialCommand]);

  // Keep-alive: the container keeps its layout size while hidden, but a
  // visibility transition can still leave xterm measuring stale cells. Refit
  // and push the new size the moment this tab becomes the visible one.
  // `visible` must stay out of the mount effect's deps — including it there
  // would re-create the PTY on every tab switch.
  useEffect(() => {
    if (!visible) return;
    const term = termRef.current;
    const fit = fitRef.current;
    if (term === null || fit === null) return;
    try {
      fit.fit();
    } catch {
      return;
    }
    if (backendIdRef.current !== null) {
      void ipc
        .terminalResize(backendIdRef.current, term.cols, term.rows)
        .catch(() => undefined);
    }
  }, [visible]);

  return <div ref={containerRef} className="h-full w-full" />;
}
