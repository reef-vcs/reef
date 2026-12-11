import type { InboxItem } from "../gen/reef/api/v1/inbox_pb";
import { href } from "../ui/router";
import { conflictHref } from "./conflict-route";
import { fleetHref } from "./fleet-route";
import { mapHref } from "./map-route";
import { proposalHref } from "./proposal-route";
import { smartlogHref } from "./smartlog-route";

/** The inbox: every repository's, or one's, scrolled to the item with key `item`. */
export function inboxHref(params: { repo?: string; item?: string } = {}): string {
  return params.repo
    ? href(`/repos/${encodeURIComponent(params.repo)}/inbox`, { item: params.item })
    : "/";
}

export function targetOf(item: InboxItem): string {
  const repo = item.repoId;
  const record = item.record;
  if (record.case === "assignment") return conflictHref({ repo, change: item.changeId });
  if (record.case === "proposal") return proposalHref({ repo, change: item.changeId });
  if (record.case === "workspace") return fleetHref({ repo, workspace: record.value.id });
  if (record.case === "overlap") return mapHref({ repo, sel: record.value.paths[0] ?? "" });
  if (item.changeId) return smartlogHref({ repo, change: item.changeId });
  return smartlogHref({ repo });
}

export function openedAt(item: InboxItem): string {
  return item.record.case === "comment"
    ? inboxHref({ repo: item.repoId, item: item.key })
    : targetOf(item);
}

export function itemHref(params: { repo: string; key: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/items/${encodeURIComponent(params.key)}`);
}
