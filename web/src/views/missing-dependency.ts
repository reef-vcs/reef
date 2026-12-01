// The command that moves a change off the change below it that left review
// (R3.11, #350): the workspace's card and a MISSING_DEPENDENCY conflict's
// (R3.35) build it here, so the two cannot drift.
import type { MissingDependency } from "../gen/reef/api/v1/lifecycle_pb";
import { reverseHex, shortId } from "../ui/ids";

const SAFE_REF = /^[A-Za-z0-9._:/-]+$/;

/**
 * `reef rebase <move> --source --onto <where>`, as `MissingDependency` names
 * it. The destination is a bookmark name an agent chose: only a plain one
 * goes into a command to copy, as the daemon's own message does (S-246).
 */
export function moveCommand(missing: MissingDependency): string {
  const move = shortId(reverseHex(missing.moveChangeId));
  const onto = /^[0-9a-f]{32}$/.test(missing.moveOnto)
    ? shortId(reverseHex(missing.moveOnto))
    : SAFE_REF.test(missing.moveOnto)
      ? missing.moveOnto
      : "<destination>";
  return `reef rebase ${move} --source --onto ${onto}`;
}
