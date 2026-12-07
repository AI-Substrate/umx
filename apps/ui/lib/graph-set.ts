// The open set of graphs (ws009 M1a, plan 133; D69 (7)): which graphs a pick, "Open all" or a scope names, and which it
// leaves out. Pure, so any picker (the sidebar list today, the ui-expert's picker next) uses the same rules.
import { MAX_OPEN, setKey } from "@/lib/graph/keys";
import type { GraphSummary, ScopeSummary } from "@/lib/types";

/** Graphs a scope or "all" left out: counted, never named (d-20). */
export type LeftOut = { secured: number; unavailable: number };

/** `open` with `alias` added (at the end, so the others keep their colours) or taken out; never empty, never past
 * MAX_OPEN. */
export function toggled(open: readonly string[], alias: string): string[] {
  if (open.includes(alias)) return open.length > 1 ? open.filter((a) => a !== alias) : [...open];
  return open.length >= MAX_OPEN ? [...open] : [...open, alias];
}

/** What "All" opens: every loaded graph the picker would open that is not secured; secured ones are counted, never
 * named, and open only when picked or while "include secured graphs" is on (d-20, D69 (7)). The view never opens an
 * idle graph by itself, since that loads it. */
export function allGraphs(graphs: readonly GraphSummary[], includeSecured = false): { aliases: string[]; leftOut: LeftOut } {
  const aliases = [...new Set(graphs.filter((g) => g.state === "loaded" && g.openable && (includeSecured || !g.secured)).map((g) => g.alias))];
  const secured = includeSecured ? 0 : new Set(graphs.filter((g) => g.openable && g.secured).map((g) => g.id)).size;
  return { aliases: aliases.slice(0, MAX_OPEN), leftOut: { secured, unavailable: Math.max(0, aliases.length - MAX_OPEN) } };
}

/** What a scope opens: its open members, plus its secured ones only while "include secured graphs" is on. */
export function scopeGraphs(s: ScopeSummary, includeSecured: boolean): { aliases: string[]; leftOut: LeftOut } {
  const all = includeSecured ? [...s.graphs, ...s.securedGraphs] : s.graphs;
  const secured = includeSecured ? s.secured - s.securedGraphs.length : s.secured;
  return { aliases: all.slice(0, MAX_OPEN), leftOut: { secured, unavailable: s.unavailable + Math.max(0, all.length - MAX_OPEN) } };
}

/** The picker's sections: what opens now, what opening loads first, and what cannot open (with its reason). */
export type PickGroup = "loaded" | "idle" | "blocked";
export function groupOf(g: GraphSummary): PickGroup {
  return !g.openable ? "blocked" : g.state === "loaded" ? "loaded" : "idle";
}

/** The graphs whose alias, repository or levels hold every word of `query` (any case, any order), in umx's order. */
export function matchGraphs<G extends Pick<GraphSummary, "alias"> & Partial<Pick<GraphSummary, "repo" | "group">>>(graphs: readonly G[], query: string): G[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return [...graphs];
  return graphs.filter((g) => {
    const a = [g.alias, g.repo ?? "", ...(g.group ?? [])].join("\n").toLowerCase();
    return words.every((w) => a.includes(w));
  });
}

/** The label of the graphs that are in no repository. */
export const NO_REPO = "Not in a repo";

/** One branch of the picker's tree: a repository (depth 0) or a level below it (1, 2). `graphs` sit at the branch
 * itself; `count` is every graph under it. */
export type Branch<G> = { key: string; label: string; depth: number; graphs: G[]; children: Branch<G>[]; count: number };

const PICK_ORDER: Record<PickGroup, number> = { loaded: 0, idle: 1, blocked: 2 };

/** Whether a branch of the tree shows its graphs: with a search, every branch (the tree holds only matches); else
 * repositories are open and levels closed unless they hold a graph on the canvas, and a branch the person opened or
 * closed (`flipped`) is the other way. */
export function branchOpen(b: Branch<Pick<GraphSummary, "alias">>, at: { query: string; canvas: readonly string[]; flipped: ReadonlySet<string> }): boolean {
  if (at.query.trim() !== "") return true;
  const byDefault = b.depth === 0 || holds(b, at.canvas);
  return at.flipped.has(b.key) ? !byDefault : byDefault;
}

/** `flipped` after the person clicks branch `key`'s header. While a search is on every branch is open (the tree holds
 * only matches), so the click changes nothing; otherwise the branches would come back the other way once the search is
 * cleared. */
export function flipBranch(flipped: ReadonlySet<string>, key: string, query: string): ReadonlySet<string> {
  if (query.trim() !== "") return flipped;
  const next = new Set(flipped);
  if (!next.delete(key)) next.add(key);
  return next;
}

function holds(b: Branch<Pick<GraphSummary, "alias">>, aliases: readonly string[]): boolean {
  return b.graphs.some((g) => aliases.includes(g.alias)) || b.children.some((c) => holds(c, aliases));
}

/** The graphs as a tree, repository > level 1 > level 2 > graphs, as umx placed them (`group` holds at most two
 * levels). Repositories and levels sort by name, the graphs in no repository last; at each branch, graphs that open
 * now come first, then those opening loads, then those that cannot open, each in umx's order. */
export function graphTree<G extends GraphSummary>(graphs: readonly G[]): Branch<G>[] {
  const roots = new Map<string, Branch<G>>();
  const branch = (key: string, label: string, depth: number): Branch<G> => ({ key, label, depth, graphs: [], children: [], count: 0 });
  for (const g of graphs) {
    const repoKey = g.repoRoot ?? g.repo ?? "";
    let at: Branch<G> = roots.get(repoKey) ?? branch(`r:${repoKey}`, g.repo ?? NO_REPO, 0);
    roots.set(repoKey, at);
    at.count++;
    for (const level of (g.group ?? []).slice(0, 2)) {
      let next: Branch<G> | undefined = at.children.find((c) => c.label === level);
      if (!next) {
        next = branch(`${at.key}/${level}`, level, at.depth + 1);
        at.children.push(next);
      }
      next.count++;
      at = next;
    }
    at.graphs.push(g);
  }
  const byName = (a: Branch<G>, b: Branch<G>) => a.label.localeCompare(b.label, undefined, { sensitivity: "base" });
  const tidy = (b: Branch<G>): Branch<G> => ({
    ...b,
    graphs: b.graphs.map((g, i) => [g, i] as const).sort(([a, i], [c, j]) => PICK_ORDER[groupOf(a)] - PICK_ORDER[groupOf(c)] || i - j).map(([g]) => g),
    children: b.children.map(tidy).sort(byName),
  });
  const repos = [...roots.values()].map(tidy);
  return [...repos.filter((r) => r.key !== "r:").sort(byName), ...repos.filter((r) => r.key === "r:")];
}

/** How many graphs under `b` are in `selected`: only rows that open count (another folder's row with the same alias
 * is not the selected one). */
export function selectedIn(b: Branch<Pick<GraphSummary, "alias" | "openable">>, selected: readonly string[]): number {
  return b.graphs.filter((g) => g.openable && selected.includes(g.alias)).length + b.children.reduce((n, c) => n + selectedIn(c, selected), 0);
}

/** The branches from the repository down to the one holding `alias`'s openable row, outermost first; null when no
 * branch holds it. */
export function branchPath<B extends Branch<Pick<GraphSummary, "alias" | "openable">>>(tree: readonly B[], alias: string): B[] | null {
  for (const b of tree) {
    if (b.graphs.some((g) => g.openable && g.alias === alias)) return [b];
    const below = branchPath(b.children as B[], alias);
    if (below) return [b, ...below];
  }
  return null;
}

/** `flipped` with every branch in `path` open once there is no search (a chip's "show it in the list"). */
export function revealed(flipped: ReadonlySet<string>, path: readonly Branch<Pick<GraphSummary, "alias">>[], canvas: readonly string[]): ReadonlySet<string> {
  const next = new Set(flipped);
  for (const b of path) if (!branchOpen(b, { query: "", canvas, flipped: next }) && !next.delete(b.key)) next.add(b.key);
  return next;
}

/** One selected graph as the dialog's "Selected" strip shows it: its alias, its levels (or its repository when it has
 * none) and, for the hover title, the repository, levels and folder. */
export type Chip = { alias: string; place: string; title: string; secured: boolean };

/** The draft's graphs as chips, in the order they were picked. */
export function selectedChips(draft: readonly string[], graphs: readonly GraphSummary[]): Chip[] {
  return draft.map((alias) => {
    const g = graphs.find((x) => x.openable && x.alias === alias) ?? graphs.find((x) => x.alias === alias);
    const group = g?.group ?? [];
    const where = [g?.repo ?? NO_REPO, ...group].join(" › ");
    return {
      alias,
      place: group.length > 0 ? group.join(" › ") : (g?.repo ?? ""),
      title: [g ? where : null, g?.path ?? null].filter(Boolean).join("\n"),
      secured: g?.secured ?? false,
    };
  });
}

/** A draft selection with `alias` added (at the end) or taken out. Unlike `toggled` it may become empty: an empty
 * draft clears the canvas. Never past MAX_OPEN. */
export function draftToggled(draft: readonly string[], alias: string): string[] {
  if (draft.includes(alias)) return draft.filter((a) => a !== alias);
  return draft.length >= MAX_OPEN ? [...draft] : [...draft, alias];
}

/** The draft plus every loaded graph in `matching` that "Open all" would take, up to MAX_OPEN; secured ones only while
 * "include secured graphs" is on, else counted (never named), and those past the cap counted as unavailable. */
export function selectMatching(draft: readonly string[], matching: readonly GraphSummary[], includeSecured: boolean): { aliases: string[]; leftOut: LeftOut } {
  const picked = allGraphs(matching, includeSecured);
  const wanted = [...new Set([...draft, ...matching.filter((g) => g.state === "loaded" && g.openable && (includeSecured || !g.secured)).map((g) => g.alias)])];
  return { aliases: wanted.slice(0, MAX_OPEN), leftOut: { secured: picked.leftOut.secured, unavailable: Math.max(0, wanted.length - MAX_OPEN) } };
}

/** The open set's key after a launch (lib/launch): a fresh one (a new link in an open tab) switches to its graphs; any
 * other fills only an empty set, and never one the person cleared. */
export function launchedKey(current: string, aliases: readonly string[], fresh: boolean, cleared: boolean): string {
  if (aliases.length === 0) return current;
  if (fresh) return setKey(aliases);
  return current || cleared ? current : setKey(aliases);
}
