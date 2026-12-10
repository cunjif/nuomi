/**
 * /btw — open the side-question panel (ADR-0047). The panel keeps the
 * question out of the transcript; this command only carries the text.
 */
import type { SlashCommand } from "./registry";

export const btwCommands: SlashCommand[] = [
  {
    name: "btw",
    category: "session",
    descriptionI18nKey: "commands.btw.description",
    args: "text",
    keywords: ["btw", "by the way", "顺便", "旁问"],
    run(args, ctx) {
      if (ctx.openBtw === undefined) {
        throw new Error(ctx.t("btw.unavailable"));
      }
      ctx.openBtw(args);
    },
  },
];
