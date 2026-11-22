import type { ReactNode } from "react";
import { Toaster } from "./components/ui/Toaster";
import { Shell } from "./features/shell/Shell";
import { useLspInstallEvents } from "./lib/lsp-install-events";

/** App root: the U8 shell plus the global toast region. */
export default function App(): ReactNode {
  // Backend install lifecycle is app-global: progress/outcome toasts survive
  // tab and page switches (and WebView reloads re-attach this listener).
  useLspInstallEvents();
  return (
    <>
      <Shell />
      <Toaster />
    </>
  );
}
