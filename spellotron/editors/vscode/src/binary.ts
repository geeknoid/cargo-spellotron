import { accessSync, constants } from "node:fs";
import { delimiter, posix, win32 } from "node:path";

type Access = (path: string, mode: number) => void;

export function findOnPath(
  name: string,
  environment: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform,
  access: Access = accessSync,
): string | undefined {
  const path = environment.PATH;
  if (path === undefined) {
    return undefined;
  }

  const windows = platform === "win32";
  const extensions = windows
    ? (environment.PATHEXT ?? ".COM;.EXE;.BAT;.CMD").split(";")
    : [""];
  const pathDelimiter = windows ? ";" : delimiter;
  const paths = windows ? win32 : posix;

  for (const directory of path.split(pathDelimiter)) {
    if (directory === "") {
      continue;
    }

    for (const extension of extensions) {
      const candidate = paths.join(directory, name + extension);

      try {
        access(candidate, constants.X_OK);
        return candidate;
      } catch {
        // Continue with the next executable form or PATH entry.
      }
    }
  }

  return undefined;
}
