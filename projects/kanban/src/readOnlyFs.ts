import type { BoardFs } from "./boardCore.ts";

/** The read side of another board's local copy (fs.ts's readIn/readBytesIn/listIn/isFileIn bound
 *  to its topic in step 13; a memFs in tests). */
export interface ReadSide {
  read(p: string): Promise<string | null>;
  readBytes(p: string): Promise<Uint8Array | null>;
  list(p: string): Promise<string[]>;
  isFile(p: string): Promise<boolean>;
}

/** Thrown when attempting to mutate a board that is only open read-only. */
export class ReadOnlyBoardError extends Error {
  constructor(slug: string) {
    super(`board “${slug}” isn't open here — open it to change it`);
    this.name = "ReadOnlyBoardError";
  }
}

/** A BoardFs over `r`: reads pass through, `isDeleted` → false, write/writeBytes/remove reject with
 *  ReadOnlyBoardError(slug). */
export function readOnlyFs(r: ReadSide, slug: string): BoardFs {
  const deny = (): Promise<never> => Promise.reject(new ReadOnlyBoardError(slug));
  return {
    read: (p) => r.read(p),
    readBytes: (p) => r.readBytes(p),
    list: (p) => r.list(p),
    isFile: (p) => r.isFile(p),
    isDeleted: () => Promise.resolve(false),
    write: deny,
    writeBytes: deny,
    remove: deny,
  };
}
