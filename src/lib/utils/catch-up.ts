import type { CatchUpProgress } from "$lib/types";

/**
 * What is shown when the app could not be asked whether a pass runs. Not knowing is not the same
 * as finished: the notices must stay until an answer says the pass ended.
 */
export const UNKNOWN_PROGRESS: CatchUpProgress = { done: 0, total: 0 };

/**
 * How far reading the vault's new notes is, for the notices in the note list and in Search.
 * Empty when that is unknown.
 */
export function catchUpCount({ done, total }: CatchUpProgress): string {
  if (total === 0) return "";
  return `${done.toLocaleString("en-US")} of ${total.toLocaleString("en-US")}`;
}

/**
 * Keep the shown progress current until every new note is read, then refresh what was listed
 * before they were. Call it only while a pass is running.
 *
 * It asks rather than listens, so a pass that ends between two steps of startup is never missed.
 * A question that fails is asked again, and what is shown stays.
 */
export async function followCatchUp(options: {
  read: () => Promise<CatchUpProgress | null>;
  show: (progress: CatchUpProgress | null) => void;
  refresh: () => Promise<void>;
  /** False once the vault these answers belong to is no longer the one shown. */
  alive: () => boolean;
  pause?: () => Promise<void>;
}): Promise<void> {
  const pause = options.pause ?? (() => new Promise((resolve) => setTimeout(resolve, 500)));
  while (options.alive()) {
    const progress = await options.read().catch(() => undefined);
    if (!options.alive()) return;
    if (progress !== undefined) options.show(progress);
    if (progress === null) return options.refresh();
    await pause();
  }
}
