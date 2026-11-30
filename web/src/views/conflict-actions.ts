// The conflict page's actions (R3.35): one at a time, each one API call
// through the web listener's allowlist, a person's at the conflict the page
// showed, and the Answer box's, which is a comment. The reducer and the calls
// are added with the page.

/** What the page can send, and the Answer box's own write. */
export type ActionName = "take" | "queue" | "allow" | "give-back" | "answer";
