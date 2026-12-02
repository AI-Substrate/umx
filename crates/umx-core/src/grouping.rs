//! Where a graph sits in a list of many (the view's Choose graphs): its repository, then at most two folder levels
//! (`umx docs get graph`, Groups). Pure: the daemon finds each graph's repository and reads its `ontology.group`.
//!
//! The rule, per repository: take the folders between the repository's top and the graph's folder, skip the names
//! `graph` and `graphs` (any case), drop the folders every one of that repository's graphs shares, and keep the next
//! two. Deeper graphs collate into their second-level folder, and a repository with one graph has no levels. A valid
//! `ontology.group` (`"A"` or `"A/B"`) replaces a graph's levels and takes no part in the shared folders. A graph in
//! no repository has no levels.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The most levels below a repository.
pub const MAX_LEVELS: usize = 2;
/// The longest level name in `ontology.group`, in characters.
pub const MAX_LEVEL_CHARS: usize = 64;

/// Folder names that say nothing about what a graph is for.
const NOISE: [&str; 2] = ["graph", "graphs"];

/// One graph to place: its repository's top folder (None outside any), its own folder, and its `ontology.group`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placing<'a> {
    pub repo: Option<&'a str>,
    pub path: &'a str,
    pub group: Option<&'a str>,
}

/// Where one graph goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grouping {
    /// The repository's top folder, None outside any.
    pub repo: Option<String>,
    /// That folder's name, the repository's label.
    pub repo_name: Option<String>,
    /// Up to [`MAX_LEVELS`] level names below the repository, outermost first.
    pub group: Vec<String>,
}

/// `ontology.group` as levels: `"A"` or `"A/B"`, each part trimmed; None when a part is empty, longer than
/// [`MAX_LEVEL_CHARS`] or holds a control character, or there are more than [`MAX_LEVELS`].
pub fn parse_group(text: &str) -> Option<Vec<String>> {
    let parts: Vec<String> = text.split('/').map(|p| p.trim().to_string()).collect();
    let fine = |p: &String| {
        !p.is_empty() && p.chars().count() <= MAX_LEVEL_CHARS && !p.chars().any(char::is_control)
    };
    (parts.len() <= MAX_LEVELS && parts.iter().all(fine)).then_some(parts)
}

/// A folder's last name: a repository's label.
pub fn folder_name(folder: &str) -> Option<&str> {
    folder.rsplit(['/', '\\']).find(|s| !s.is_empty())
}

/// Each graph's place, in the order given. Every graph of one repository must be in `graphs`, since the folders
/// they share depend on all of them.
pub fn place(graphs: &[Placing<'_>]) -> Vec<Grouping> {
    let own: Vec<Option<Vec<String>>> = graphs
        .iter()
        .map(|g| g.group.and_then(parse_group))
        .collect();
    let folders: Vec<Vec<&str>> = graphs
        .iter()
        .map(|g| g.repo.map_or_else(Vec::new, |root| between(root, g.path)))
        .collect();
    // Per repository, the folders every graph without its own group shares: the first one's, cut to what each
    // other one has in common with it.
    let mut shared: BTreeMap<Option<&str>, (&[&str], usize)> = BTreeMap::new();
    for ((g, f), o) in graphs.iter().zip(&folders).zip(&own) {
        if o.is_some() {
            continue;
        }
        shared
            .entry(g.repo)
            .and_modify(|(first, n)| {
                *n = first[..*n]
                    .iter()
                    .zip(f.iter())
                    .take_while(|(a, b)| a == b)
                    .count()
            })
            .or_insert((f.as_slice(), f.len()));
    }
    graphs
        .iter()
        .zip(folders.iter())
        .zip(own)
        .map(|((g, f), o)| {
            let group = o.unwrap_or_else(|| {
                let skip = shared.get(&g.repo).map_or(0, |(_, n)| *n);
                f.iter()
                    .skip(skip)
                    .take(MAX_LEVELS)
                    .map(|s| s.to_string())
                    .collect()
            });
            Grouping {
                repo: g.repo.map(str::to_string),
                repo_name: g.repo.and_then(folder_name).map(str::to_string),
                group,
            }
        })
        .collect()
}

/// The folders between `root` and `path`'s own folder, without the noise names; none when `path` is not below
/// `root`.
fn between<'a>(root: &str, path: &'a str) -> Vec<&'a str> {
    let Some(rest) = path.strip_prefix(root.trim_end_matches(['/', '\\'])) else {
        return Vec::new();
    };
    if !rest.is_empty() && !rest.starts_with(['/', '\\']) {
        return Vec::new();
    }
    let mut names: Vec<&str> = rest.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    names.pop();
    names.retain(|n| !NOISE.iter().any(|noise| n.eq_ignore_ascii_case(noise)));
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn placed(graphs: &[(Option<&str>, &str, Option<&str>)]) -> Vec<Vec<String>> {
        let input: Vec<Placing> = graphs
            .iter()
            .map(|(repo, path, group)| Placing {
                repo: *repo,
                path,
                group: *group,
            })
            .collect();
        place(&input).into_iter().map(|g| g.group).collect()
    }

    fn levels(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_shared_top_is_dropped_and_the_next_two_folders_are_the_levels() {
        let r = Some("/r/work");
        let got = placed(&[
            (r, "/r/work/scratch/Team/FY27/North/day1/graph", None),
            (r, "/r/work/scratch/Team/FY27/South/graphs/south", None),
            (r, "/r/work/scratch/Team/FY26/East/graph", None),
            (r, "/r/work/scratch/Team/shared/graphs/notes", None),
        ]);
        assert_eq!(
            got,
            vec![
                levels(&["FY27", "North"]),
                levels(&["FY27", "South"]),
                levels(&["FY26", "East"]),
                levels(&["shared"]),
            ]
        );
    }

    #[test]
    fn graph_and_graphs_folders_are_skipped_in_any_case() {
        let r = Some("/r");
        let got = placed(&[
            (r, "/r/Graphs/a/GRAPH/one", None),
            (r, "/r/graphs/b/two", None),
        ]);
        assert_eq!(got, vec![levels(&["a"]), levels(&["b"])]);
    }

    #[test]
    fn deeper_graphs_collate_into_their_second_level_folder() {
        let r = Some("/c");
        let got = placed(&[
            (r, "/c/clients/alpha/2026/q1/graph", None),
            (r, "/c/clients/alpha/2026/q2/workshops/day1/graph", None),
            (r, "/c/clients/beta/engagements/2026/graph", None),
            (r, "/c/internal/hiring/graph", None),
        ]);
        assert_eq!(
            got,
            vec![
                levels(&["clients", "alpha"]),
                levels(&["clients", "alpha"]),
                levels(&["clients", "beta"]),
                levels(&["internal", "hiring"]),
            ]
        );
    }

    #[test]
    fn a_repo_with_one_graph_has_no_levels() {
        let got = placed(&[
            (Some("/a"), "/a/deep/down/here/graph", None),
            (Some("/b"), "/b/x/one", None),
            (Some("/b"), "/b/y/two", None),
        ]);
        assert_eq!(got, vec![levels(&[]), levels(&["x"]), levels(&["y"])]);
    }

    #[test]
    fn a_graph_in_no_repo_has_no_repo_and_no_levels() {
        let input = [
            Placing {
                repo: None,
                path: "/tmp/one/two/graph",
                group: None,
            },
            Placing {
                repo: None,
                path: "/tmp/other/graph",
                group: None,
            },
        ];
        assert_eq!(
            place(&input),
            vec![Grouping::default(), Grouping::default()]
        );
    }

    #[test]
    fn the_repo_label_is_its_folder_name() {
        let input = [Placing {
            repo: Some("/home/me/repos/work-notes/"),
            path: "/home/me/repos/work-notes/g",
            group: None,
        }];
        let got = place(&input);
        assert_eq!(got[0].repo_name.as_deref(), Some("work-notes"));
        assert_eq!(got[0].repo.as_deref(), Some("/home/me/repos/work-notes/"));
        // A graph folder that is itself the repository's top (a worktree or submodule holds a .git file there).
        let top = [Placing {
            repo: Some("C:\\work\\wt"),
            path: "C:\\work\\wt",
            group: None,
        }];
        assert_eq!(place(&top)[0].repo_name.as_deref(), Some("wt"));
        assert!(place(&top)[0].group.is_empty());
    }

    #[test]
    fn windows_separators_split_folders_too() {
        let r = Some("C:\\r");
        let got = placed(&[
            (r, "C:\\r\\docs\\a\\graph", None),
            (r, "C:\\r\\docs\\b\\graph", None),
        ]);
        assert_eq!(got, vec![levels(&["a"]), levels(&["b"])]);
    }

    #[test]
    fn a_path_outside_its_repo_or_a_name_that_only_starts_alike_has_no_levels() {
        let r = Some("/r/app");
        let got = placed(&[
            (r, "/r/application/x/graph", None),
            (r, "/r/app/y/graph", None),
            (r, "/r/app/z/graph", None),
        ]);
        assert_eq!(got, vec![levels(&[]), levels(&["y"]), levels(&["z"])]);
    }

    #[test]
    fn an_own_group_replaces_the_levels_and_keeps_out_of_the_shared_top() {
        let r = Some("/r");
        let got = placed(&[
            (r, "/r/top/a/graph", None),
            (r, "/r/top/b/graph", None),
            (r, "/elsewhere/graph", Some(" Clients / Alpha ")),
            (r, "/r/top/c/graph", Some("Solo")),
        ]);
        assert_eq!(
            got,
            vec![
                levels(&["a"]),
                levels(&["b"]),
                levels(&["Clients", "Alpha"]),
                levels(&["Solo"]),
            ]
        );
        // The repository is still the one the folder is in.
        let input = [Placing {
            repo: Some("/r"),
            path: "/r/x/graph",
            group: Some("A/B"),
        }];
        assert_eq!(place(&input)[0].repo_name.as_deref(), Some("r"));
    }

    #[test]
    fn an_invalid_own_group_is_ignored() {
        for bad in [
            "",
            " ",
            "A//B",
            "/A",
            "A/",
            "A/B/C",
            "A/\u{7}",
            &"x".repeat(65),
        ] {
            assert_eq!(parse_group(bad), None, "{bad:?}");
        }
        assert_eq!(parse_group("A"), Some(levels(&["A"])));
        assert_eq!(parse_group(&"x".repeat(64)), Some(vec!["x".repeat(64)]));
        let r = Some("/r");
        let got = placed(&[(r, "/r/a/graph", Some("A/B/C")), (r, "/r/b/graph", None)]);
        assert_eq!(got, vec![levels(&["a"]), levels(&["b"])]);
    }
}
