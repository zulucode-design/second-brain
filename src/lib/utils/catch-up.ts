import type { CatchUpProgress } from "$lib/types";

/** How far reading the vault's new notes is, for the notices in the note list and in Search. */
export function catchUpCount({ done, total }: CatchUpProgress): string {
  return `${done.toLocaleString("en-US")} of ${total.toLocaleString("en-US")}`;
}

/**
 * Keep the shown progress current until every new note is read, then refresh what was listed
 * before they were. Call it only while a pass is running.
 *
 * It asks rather than listens, so a pass that ends between two steps of startup is never missed.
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
    const progress = await options.read();
    if (!options.alive()) return;
    options.show(progress);
    if (!progress) return options.refresh();
    await pause();
  }
}
