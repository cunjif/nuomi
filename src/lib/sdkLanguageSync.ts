/**
 * Boot-time bridge from the SDK plugin registry into the editor language
 * registry (ADR-0037 completion). One shared TanStack Query key
 * (`sdk-entries`) means the Plugins page and this hook always see the same
 * snapshot; applying it updates the extension map and the LSP language set.
 */
import { useEffect } from "react";
import { useQuery } from "@tanstack/react-query";
import { ipc } from "./ipc/client";
import { applySdkLanguageEntries } from "./languageRegistry";

export function useSdkLanguageSync(enabled: boolean): void {
  const query = useQuery({
    queryKey: ["sdk-entries"],
    queryFn: () => ipc.sdkListConfigs(),
    enabled,
    // Plugin enable/disable changes are rare; a short stale window lets a
    // remount after a Plugins-page mutation pick up the new snapshot without
    // polling continuously.
    staleTime: 10_000,
    refetchOnWindowFocus: true,
  });

  useEffect(() => {
    if (query.data !== undefined) applySdkLanguageEntries(query.data);
  }, [query.data]);
}
