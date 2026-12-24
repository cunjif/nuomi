/**
 * Persistent steward event bridge. Shell mounts `StewardRuntime` once at the
 * app level so switching away from the steward page never unsubscribes the
 * session channel; StewardChat falls back to a local bridge when rendered
 * standalone (tests) outside that provider.
 */
import { createContext, useContext } from "react";
import type { ReactNode } from "react";
import { useDomainEvents } from "../../lib/events/useDomainEvents";
import { sessionChannel } from "../../lib/events/types";
import { useStewardStore } from "../../lib/store/stewardStore";
import { StewardConversationBridge } from "./StewardConversationBridge";

const StewardRuntimeContext = createContext(false);

function StewardEventBridge(): ReactNode {
  const sessionId = useStewardStore((s) => s.sessionId);
  useDomainEvents(sessionId !== null ? [sessionChannel(sessionId)] : [], (batch) => {
    useStewardStore.getState().applyStreamEvents(batch);
  });
  return null;
}

export function StewardRuntime({ children }: { children: ReactNode }): ReactNode {
  return (
    <StewardRuntimeContext.Provider value={true}>
      <StewardEventBridge />
      <StewardConversationBridge />
      {children}
    </StewardRuntimeContext.Provider>
  );
}

/** Local fallback bridge for standalone StewardChat renders (tests). */
export function StandaloneStewardBridge(): ReactNode {
  const runtimeActive = useContext(StewardRuntimeContext);
  return runtimeActive ? null : <StewardEventBridge />;
}
