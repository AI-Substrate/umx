---
id: 238
title: Graphs are listed by repository and up to two folder levels; set ontology.group to place one by hand
route: multi-graph
status: current
source: Project lead 2026-12-02 ("too many graphs, arrange them by repo, then at most 2 levels of parents"), graph groups PR
reqs: []
supersedes: none
---
## Do
When a person has many graphs, `umx graph list --all` (and `umx graph list` for the loaded ones) says where each sits:
`repo_name` (the repository's folder name, null outside any), `repo` (its top folder) and `group` (up to two folder
names below the folders all of that repository's graphs share, with `graph` and `graphs` skipped). The view's Choose
graphs dialog shows the same tree, with a filter that also matches repository and level names.

When a graph lands in the wrong place, set `ontology.group` in its graph.json by hand to `"A"` or `"A/B"` and load it
again. Run `umx check --graph <alias>`: `group_invalid` means the value broke the rule and the folders were used.

## Don't
Don't move graph folders just to change how they are listed: the group override does that without breaking paths,
Graphfiles or `root:repo` pointers.

Don't put client or secret words in `ontology.group`: it is shown in lists and the view like the alias. `umx check
--lint` scans it as `graph:group`.

Don't expect a secured graph that is not loaded to show its own group: it is placed by its folders until it loads.

## Example
    umx graph list --all
    # a row: "alias": "north_d1", "repo_name": "notes", "group": ["FY27", "North"]
    # graph.json: "ontology": { "group": "FY27/North", ... }
    umx check --graph north_d1

## Why
With dozens of graphs the flat picker was hard to scan. Folders already say what a graph is for, so umx uses them,
drops the shared top so the levels say something, and caps the depth at two so the tree stays short.
