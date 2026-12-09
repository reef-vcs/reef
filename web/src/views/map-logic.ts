// The Map page's pure parts (R3.36): where each row sits under the focus,
// which workspaces are on it, which pairs of them share files, and the heat
// presence paints over it. Plain values for the page to render.
import { timestampDate, type Timestamp } from "@bufbuild/protobuf/wkt";
import { PresenceKind, type Presence } from "../gen/reef/api/v1/presence_pb";
import type { MapArea, MappedWorkspace } from "../gen/reef/api/v1/workspaces_pb";
import { nameOf } from "./files-logic";

/** Rows the tree shows at most; the rest are counted. */
export const MAX_ROWS = 2000;
/** Pairs "Same files" lists at most. */
export const SHOWN_PAIRS = 20;
/** The detail's areas, and its landed paths, at most. */
export const SHOWN_AREAS = 20;

/** "1 commit landed", "N commits landed" or "200+ commits landed". */
export function landedWords(count: number, cut: boolean): string {
  if (cut) return "200+ commits landed";
  return `${String(count)} ${count === 1 ? "commit" : "commits"} landed`;
}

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

/** A timestamp in milliseconds, `0` when absent. */
function ms(at: Timestamp | undefined): number {
  return at ? timestampDate(at).getTime() : 0;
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
      newest: Math.max(ms(pair.a.writtenAt), ms(pair.b.writtenAt)),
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
        updatedAt: ms(presence.updatedAt),
      });
    }
  }
  return found;
}

/** A word a row takes: the first one that applies, then the rest in `also`. */
export type NowWord = "about to edit" | "editing" | "landed" | "";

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
  now: NowWord;
  /** The other words that apply, in `now`'s precedence. */
  also: NowWord[];
  /** A pair lists this path, or it is a directory above one. */
  marked: boolean;
}

/** The directory holding `path`, `""` at the root. */
function parentOf(path: string): string {
  const trimmed = path.replace(/\/$/, "");
  const slash = trimmed.lastIndexOf("/");
  return slash < 0 ? "" : trimmed.slice(0, slash + 1);
}

/**
 * `path`, then each directory above it up to the focus, innermost first. A
 * path the focus does not hold is its own chain.
 */
function chainOf(path: string, focus: string): string[] {
  const found: string[] = [];
  for (let at = path; ;) {
    found.push(at);
    if (at === focus || !isUnder(at, focus)) return found;
    const up = parentOf(at);
    if (up === at) return found;
    at = up;
  }
}

/** What the read's areas, landings, presence and pairs say about one path. */
interface Facts {
  /** The changed paths the areas at or under it hold. */
  files: number;
  /** The workspaces whose areas are at or under it, newest written first. */
  ids: string[];
  /** The workspaces already in `ids`. */
  seen: Set<string>;
  declared: boolean;
  editing: boolean;
  landed: boolean;
  marked: boolean;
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
    (a, b) => ms(b.writtenAt) - ms(a.writtenAt) || byName(a.workspaceId, b.workspaceId),
  );

  // A directory area stands for everything under it: its count is the row's,
  // nothing under it is a row of its own, and what is under it still counts.
  const rolled = new Map<string, number>();
  const roll = (area: MapArea) => {
    if (area.path.endsWith("/") && area.path !== "/" && area.path !== focus) {
      rolled.set(area.path, Math.max(rolled.get(area.path) ?? 0, area.files));
    }
  };
  for (const workspace of ordered) for (const area of workspace.areas) roll(area);
  for (const area of landed) roll(area);

  const facts = new Map<string, Facts>();
  const nodes = new Set<string>();
  const factsOf = (path: string) => {
    let found = facts.get(path);
    if (found === undefined) {
      found = {
        files: 0,
        ids: [],
        seen: new Set(),
        declared: false,
        editing: false,
        landed: false,
        marked: false,
      };
      facts.set(path, found);
    }
    return found;
  };

  // One walk per source: its facts and each ancestor's up to the focus, and a
  // node for each path no rolled directory holds.
  const walk = (path: string, visit: (found: Facts) => void) => {
    if (path === "/") {
      if (focus === "") visit(factsOf(focus));
      return;
    }
    const chain = chainOf(path, focus);
    // Everything under the nearest rolled directory has no row of its own.
    const heldAt = chain.findIndex((up, at) => at > 0 && rolled.has(up));
    for (let at = Math.max(0, heldAt); at < chain.length; at++) {
      const up = chain[at] ?? "";
      visit(factsOf(up));
      if (up !== focus) nodes.add(up);
    }
  };

  for (const workspace of ordered) {
    for (const area of workspace.areas) {
      walk(area.path, (found) => {
        found.files += area.files;
        if (area.files > 0 && !found.seen.has(workspace.workspaceId)) {
          found.seen.add(workspace.workspaceId);
          found.ids.push(workspace.workspaceId);
        }
      });
    }
  }
  for (const area of landed) {
    walk(area.path, (found) => {
      found.landed = true;
    });
  }
  for (const spot of painted) {
    walk(spot.path, (found) => {
      if (spot.declared) found.declared = true;
      else found.editing = true;
    });
  }
  for (const pair of shared) {
    for (const path of pair.paths) {
      walk(path, (found) => {
        found.marked = true;
      });
    }
  }

  // The focus's unchanged directories: one row each, children not shown.
  const cold = new Set<string>();
  for (const name of listing) {
    const path = `${focus}${name.replace(/\/$/, "")}/`;
    if (nodes.has(path)) continue;
    nodes.add(path);
    cold.add(path);
  }

  let focusRolled = 0;
  for (const workspace of ordered) {
    for (const area of workspace.areas) {
      if (area.path === "/" || area.path === focus) {
        focusRolled = Math.max(focusRolled, area.files);
      }
    }
  }

  const children = new Map<string, string[]>();
  for (const path of nodes) {
    const up = parentOf(path);
    const list = children.get(up);
    if (list === undefined) children.set(up, [path]);
    else list.push(path);
  }
  const rowOrder = (a: string, b: string) =>
    Number(!a.endsWith("/")) - Number(!b.endsWith("/")) || byName(nameOf(a), nameOf(b));

  const rowOf = (path: string, name: string, depth: number): Row => {
    const isFocus = path === focus;
    const dir = isFocus || path.endsWith("/");
    const found = facts.get(path);
    const words: { word: NowWord; applies: boolean }[] = [
      { word: "about to edit", applies: found?.declared ?? false },
      { word: "editing", applies: found?.editing ?? false },
      { word: "landed", applies: found?.landed ?? false },
    ];
    const now = words.find((entry) => entry.applies)?.word ?? "";
    return {
      path,
      name,
      depth,
      dir,
      cold: !isFocus && dir && cold.has(path),
      rolled: isFocus ? focusRolled : dir ? (rolled.get(path) ?? 0) : 0,
      workspaces: found?.ids ?? [],
      files: found?.files ?? 0,
      now,
      also: words.filter((entry) => entry.applies && entry.word !== now).map((entry) => entry.word),
      marked: found?.marked ?? false,
    };
  };

  const built: Row[] = [rowOf(focus, nameOf(focus), 0)];
  let total = 1;
  const emit = (parent: string, depth: number) => {
    for (const start of (children.get(parent) ?? []).slice().sort(rowOrder)) {
      let path = start;
      let name = nameOf(path);
      if (path.endsWith("/") && !cold.has(path)) {
        for (;;) {
          const only = children.get(path) ?? [];
          const next = only.length === 1 ? only[0] : undefined;
          if (next === undefined || !next.endsWith("/") || cold.has(next)) break;
          path = next;
          name = `${name}/${nameOf(next)}`;
        }
      }
      total += 1;
      if (built.length < MAX_ROWS) built.push(rowOf(path, name, depth));
      if (path.endsWith("/") && !cold.has(path)) emit(path, depth + 1);
    }
  };
  emit(focus, 1);
  return { rows: built, more: Math.max(0, total - MAX_ROWS) };
}
