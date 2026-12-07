---
id: 239
title: The Choose graphs dialog shows what is selected as chips, so a graph checked in a closed branch is never lost
route: multi-graph
status: current
source: Project lead 2026-12-07 ("if I select a graph and then collapse its parent and select another one, I can't find what the first one was"), picker selected chips PR
reqs: []
supersedes: none
---
## Do
When you help a person pick graphs in the view (`umx ui`, then G or "Choose graphs"), point them at the Selected strip
under the filter box. It shows every checked graph as a chip, in the order they were picked, with its levels
("FY27 › North"; the hover title adds the repository and folder). The X on a chip, or Backspace or Delete on a focused
chip, unchecks that graph, even when its branch is closed. Clicking a chip opens the branches above its graph (and
clears a filter that hides it) and scrolls to its row. A closed branch says how many of its graphs are selected
("North 6 · 2 selected").

## Don't
Don't treat the strip as a separate selection: it and the tree's checkboxes are one draft, and nothing opens until
"Open N graphs". The 12-graph limit, "Select all loaded", "Select none", scopes and the secured switch change both.

Don't expect a chip for a graph the dialog cannot open: only a row that opens can be checked, so a second folder's row
with the same alias is never the selected one and is not counted in a branch.

## Example
    umx ui
    # In the view: press G, check north_a in FY27 › North, close FY27, check south in FY27 › South.
    # The strip shows "north_a FY27 › North" and "south FY27 › South"; FY27 reads "FY27 4 · 2 selected".
    # Click the north_a chip: FY27 and North open and its row scrolls into view. Its X unchecks it.

## Why
With many graphs in a tree of repositories and levels, a graph checked inside a branch that was closed again had no
visible trace. The strip is a second place for the same selection, so the person can always see, find and remove what
they picked.
