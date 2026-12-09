// The Map page's pure parts (R3.36): where each row sits under the focus,
// which workspaces are on it, which pairs of them share files, and the heat
// presence paints over it. Plain values for the page to render.
import { timestampDate } from "@bufbuild/protobuf/wkt";
import { PresenceKind, type Presence } from "../gen/reef/api/v1/presence_pb";
import type { MapArea, MappedWorkspace } from "../gen/reef/api/v1/workspaces_pb";
import { nameOf } from "./files-logic";

/** Rows the tree shows at most; the rest are counted. */
export const MAX_ROWS = 2000;
/** Pairs "Same files" lists at most. */
export const SHOWN_PAIRS = 20;
/** Areas a workspace's detail names at most. */
export const SHOWN_AREAS = 20;

/** Whether `path` is `dir` or under it; `dir` empty is the whole tree, a directory ends in `/`. */
export function isUnder(path: string, dir: string): boolean {
  if (dir === "") return true;
  if (path === dir) return true;
  return dir.endsWith("/") && (path.startsWith(dir) || path === dir.slice(0, -1));
}

/** Two active workspaces whose changes change a file in common, once per pair. */
export interface Pair {
  a: MappedWorkspace;
  b: MappedWorkspace;
  /** The paths either one's overlap lists, in string order. */
  paths: string[];
  /** The larger of the two lists' `path_count`. */
  pathCount: number;
  /** The later of the two workspaces' `written_at`, in milliseconds. */
  newest: number;
}

function writtenMs(workspace: MappedWorkspace): number {
  return workspace.writtenAt ? timestampDate(workspace.writtenAt).getTime() : 0;
}

function updatedMs(presence: Presence): number {
  return presence.updatedAt ? timestampDate(presence.updatedAt).getTime() : 0;
}

/** `a` before `b` in JavaScript string order. */
function byName(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/**
 * The pairs among `workspaces`: a listed workspace's active overlap with
 * another listed workspace, whichever side's list names the other, both
 * lists' paths merged. Newest written first, then by ids.
 */
export function pairs(workspaces: MappedWorkspace[]): Pair[] {
  const listed = new Map(workspaces.map((workspace) => [workspace.workspaceId, workspace]));
  const found = new Map<
    string,
    { a: MappedWorkspace; b: MappedWorkspace; paths: Set<string>; pathCount: number }
  >();
  for (const workspace of workspaces) {
    for (const overlap of workspace.overlaps) {
      if (!overlap.active) continue;
      const other = listed.get(overlap.workspaceId);
      if (!other || other.workspaceId === workspace.workspaceId) continue;
      const [a, b] =
        workspace.workspaceId < other.workspaceId ? [workspace, other] : [other, workspace];
      const key = `${a.workspaceId}\n${b.workspaceId}`;
      let pair = found.get(key);
      if (!pair) found.set(key, (pair = { a, b, paths: new Set(), pathCount: 0 }));
      for (const path of overlap.paths) pair.paths.add(path);
      pair.pathCount = Math.max(pair.pathCount, overlap.pathCount);
    }
  }
  return [...found.values()]
    .map((pair) => ({
      a: pair.a,
      b: pair.b,
      paths: [...pair.paths].sort(byName),
      pathCount: pair.pathCount,
      newest: Math.max(writtenMs(pair.a), writtenMs(pair.b)),
    }))
    .sort(
      (x, y) =>
        y.newest - x.newest ||
        byName(x.a.workspaceId, y.a.workspaceId) ||
        byName(x.b.workspaceId, y.b.workspaceId),
    );
}

/** A path a live `EDITING` entry names. */
export interface Heat {
  path: string;
  /** Declared by a client before the write, rather than observed after a snapshot. */
  declared: boolean;
  /** The agents the entry belongs to. */
  agents: string[];
  workspaceId: string;
  /** When the entry was last reported, in milliseconds. */
  updatedAt: number;
}

/**
 * The heat `entries` paint in repository `repoId`: every live `EDITING` entry
 * with paths, one `Heat` per path. `byEntry` names each entry's agents
 * (`joinAgents`').
 */
export function heat(
  entries: Iterable<Presence>,
  repoId: string,
  byEntry: ReadonlyMap<string, string[]>,
): Heat[] {
  const found: Heat[] = [];
  for (const presence of entries) {
    if (presence.repoId !== repoId || presence.kind !== PresenceKind.EDITING) continue;
    const agents = byEntry.get(presence.id) ?? [presence.agent];
    for (const path of presence.paths) {
      found.push({
        path,
        declared: !presence.byDaemon,
        agents,
        workspaceId: presence.workspaceId,
        updatedAt: updatedMs(presence),
      });
    }
  }
  return found;
}

/** One row of the tree. */
export interface Row {
  /** The row's path: a file, or a directory ending in `/`; the focus row's is `focus`. */
  path: string;
  /** Its name; a joined directory's holds each name of the chain, `web/src`. */
  name: string;
  /** Its depth below the focus, the focus row 0. */
  depth: number;
  dir: boolean;
  /** A directory of the focus's listing that is unchanged: its children are not shown. */
  cold: boolean;
  /** A directory area's `files`: how many changed paths it holds (0 otherwise). */
  rolled: number;
  /** The workspaces whose areas are at or under it, newest written first. */
  workspaces: string[];
  /** The changed paths those areas hold. */
  files: number;
  /** The first word that applies. */
  now: "" | "editing" | "about to edit" | "landed";
  /** The other words that apply, in `now`'s precedence. */
  also: string[];
  /** A pair lists this path, or it is a directory above one. */
  marked: boolean;
}

/** The directories between `focus` and `path`, outermost first, each ending in `/`. */
function ancestorsOf(path: string, focus: string): string[] {
  const names = path.slice(focus.length).replace(/\/$/, "").split("/");
  names.pop();
  const found: string[] = [];
  let prefix = focus;
  for (const name of names) {
    prefix = `${prefix}${name}/`;
    found.push(prefix);
  }
  return found;
}

/** The directory holding `path`, `""` at the root. */
function parentOf(path: string): string {
  const trimmed = path.replace(/\/$/, "");
  const slash = trimmed.lastIndexOf("/");
  return slash < 0 ? "" : trimmed.slice(0, slash + 1);
}

/**
 * The tree's rows under `focus`: the focus itself, then every directory and
 * file the read's areas, the last hour's landings or presence reach, and the
 * focus's own unchanged directories from `listing`, directories first and by
 * name at every level. `more` counts the rows past `MAX_ROWS`.
 */
export function rows(
  focus: string,
  workspaces: MappedWorkspace[],
  landed: MapArea[],
  listing: string[],
  painted: Heat[],
  shared: Pair[],
): { rows: Row[]; more: number } {
  const ordered = [...workspaces].sort(
    (a, b) => writtenMs(b) - writtenMs(a) || byName(a.workspaceId, b.workspaceId),
  );
  const dirs = new Map<string, { cold: boolean; rolled: number }>();
  const files = new Set<string>();
  const addDir = (path: string) => {
    let dir = dirs.get(path);
    if (!dir) dirs.set(path, (dir = { cold: false, rolled: 0 }));
    return dir;
  };
  const add = (path: string) => {
    for (const dir of ancestorsOf(path, focus)) addDir(dir);
    if (path.endsWith("/")) addDir(path);
    else files.add(path);
  };
  for (const workspace of ordered) {
    for (const area of workspace.areas) {
      if (area.path === "/" || area.path === focus) continue;
      add(area.path);
      if (area.path.endsWith("/")) {
        const dir = addDir(area.path);
        dir.rolled = Math.max(dir.rolled, area.files);
      }
    }
  }
  for (const area of landed) {
    if (area.path === "/" || area.path === focus) continue;
    add(area.path);
    if (area.path.endsWith("/")) {
      const dir = addDir(area.path);
      dir.rolled = Math.max(dir.rolled, area.files);
    }
  }
  for (const spot of painted) if (spot.path !== focus) add(spot.path);
  // A directory area stands for everything under it: no children of its own.
  for (const [path, dir] of [...dirs]) {
    if (dir.rolled === 0) continue;
    for (const under of [...dirs.keys()])
      if (under !== path && isUnder(under, path)) dirs.delete(under);
    for (const file of [...files]) if (isUnder(file, path)) files.delete(file);
  }
  // The focus's unchanged directories: one row each, children not shown.
  for (const name of listing) {
    const path = `${focus}${name.replace(/\/$/, "")}/`;
    if (!dirs.has(path)) addDir(path).cold = true;
  }

  const children = new Map<string, string[]>();
  for (const path of [...dirs.keys(), ...files]) {
    const parent = parentOf(path);
    const list = children.get(parent);
    if (list) list.push(path);
    else children.set(parent, [path]);
  }
  const rowOrder = (a: string, b: string) =>
    Number(!a.endsWith("/")) - Number(!b.endsWith("/")) || byName(nameOf(a), nameOf(b));

  const focusRolled = Math.max(
    0,
    ...ordered.flatMap((workspace) =>
      workspace.areas
        .filter((area) => area.path === "/" || area.path === focus)
        .map((area) => area.files),
    ),
  );

  const build = (path: string, name: string, depth: number, isFocus: boolean): Row => {
    const dir = isFocus || path.endsWith("/");
    const ids: string[] = [];
    let count = 0;
    for (const workspace of ordered) {
      let sum = 0;
      for (const area of workspace.areas) if (isUnder(area.path, path)) sum += area.files;
      if (sum === 0) continue;
      ids.push(workspace.workspaceId);
      count += sum;
    }
    const declared = painted.some((spot) => spot.declared && isUnder(spot.path, path));
    const editing = painted.some((spot) => !spot.declared && isUnder(spot.path, path));
    const wasLanded = landed.some(
      (area) => isUnder(area.path, path) || (dir && isUnder(path, area.path)),
    );
    const words: { word: Row["now"]; applies: boolean }[] = [
      { word: "about to edit", applies: declared },
      { word: "editing", applies: editing },
      { word: "landed", applies: wasLanded },
    ];
    const now = words.find((entry) => entry.applies)?.word ?? "";
    return {
      path,
      name,
      depth,
      dir,
      cold: !isFocus && path.endsWith("/") && (dirs.get(path)?.cold ?? false),
      rolled: isFocus ? focusRolled : path.endsWith("/") ? (dirs.get(path)?.rolled ?? 0) : 0,
      workspaces: ids,
      files: count,
      now,
      also: words.filter((entry) => entry.applies && entry.word !== now).map((entry) => entry.word),
      marked: shared.some((pair) =>
        pair.paths.some((listed) => (dir ? isUnder(listed, path) : listed === path)),
      ),
    };
  };

  const built: Row[] = [build(focus, nameOf(focus), 0, true)];
  const emit = (parent: string, depth: number) => {
    for (const start of (children.get(parent) ?? []).slice().sort(rowOrder)) {
      let path = start;
      let name = nameOf(path);
      if (path.endsWith("/") && !dirs.get(path)?.cold) {
        for (;;) {
          const only = children.get(path) ?? [];
          const next = only.length === 1 ? only[0] : undefined;
          if (next === undefined || !next.endsWith("/") || dirs.get(next)?.cold) break;
          path = next;
          name = `${name}/${nameOf(next)}`;
        }
      }
      built.push(build(path, name, depth, false));
      if (path.endsWith("/") && !dirs.get(path)?.cold) emit(path, depth + 1);
    }
  };
  emit(focus, 1);
  return { rows: built.slice(0, MAX_ROWS), more: Math.max(0, built.length - MAX_ROWS) };
}
