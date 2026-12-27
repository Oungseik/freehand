//! Project-relative file and directory suggestions for `@` mentions.
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

const MAX_SUGGESTIONS: usize = 200;

#[derive(Default, PartialEq)]
struct Scope {
    root: PathBuf,
    extra: Vec<PathBuf>,
    recursive: bool,
    hidden: bool,
}

#[derive(Default)]
pub(crate) struct FileIndex {
    scope: Scope,
    // Keep the original spelling for insertion and fold case only once per entry.
    paths: Vec<(String, String)>,
}

impl FileIndex {
    fn scan(scope: Scope) -> Self {
        let mut paths = Vec::new();
        for root in std::iter::once(&scope.root).chain(&scope.extra) {
            paths.extend(
                WalkBuilder::new(root)
                    .require_git(false)
                    .ignore(false)
                    .hidden(!scope.hidden)
                    .max_depth((!scope.recursive).then_some(1))
                    .filter_entry(|entry| entry.file_name() != ".git")
                    .build()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.depth() > 0)
                    .filter_map(|entry| {
                        let rel = entry.path().strip_prefix(root).ok()?.to_str()?;
                        if rel.chars().any(char::is_control) {
                            return None;
                        }
                        let mut path = if root == &scope.root {
                            rel.to_owned()
                        } else {
                            entry.path().to_str()?.to_owned()
                        };
                        if entry.file_type()?.is_dir() {
                            path.push('/');
                        }
                        let folded = rel.to_lowercase();
                        Some((path, folded))
                    }),
            );
        }
        Self { scope, paths }
    }

    pub fn matches(
        &mut self,
        cwd: &str,
        extra: &[PathBuf],
        prefix: &str,
    ) -> Option<Vec<(String, String)>> {
        // Keep project searches rooted at cwd so even an explicitly typed path
        // can't bypass an ignored parent directory. Elsewhere, only list siblings.
        let root = extra
            .iter()
            .filter_map(|r| r.to_str())
            .find(|r| prefix.strip_prefix(r).is_some_and(|s| s.starts_with('/')))
            .unwrap_or(cwd);
        let relative = prefix
            .strip_prefix(root)
            .and_then(|p| p.strip_prefix('/'))
            .or_else(|| prefix.strip_prefix("./"))
            .unwrap_or(prefix);
        let external = relative.starts_with('/') || relative.starts_with("../");
        let query = if external {
            relative.rsplit('/').next()?
        } else {
            relative
        };
        let base = prefix.strip_suffix(query)?;
        let scope = Scope {
            root: if external {
                Path::new(cwd).join(base)
            } else {
                root.into()
            },
            extra: if base.is_empty() {
                extra.to_vec()
            } else {
                Vec::new()
            },
            recursive: !external && !matches!(query, "" | "." | ".."),
            hidden: query.starts_with('.') || query.contains("/."),
        };
        // Bare @ lists just the root. Reuse the recursive index as the name grows.
        if prefix.is_empty() || self.scope != scope {
            *self = Self::scan(scope);
        }
        let query = query.to_lowercase();
        let mut hits: Vec<_> = self
            .paths
            .iter()
            .filter_map(|(path, folded)| {
                let score = rank(folded.trim_end_matches('/'), &query)?;
                Some((score, path.len(), path))
            })
            .collect();
        if hits.is_empty() && !query.ends_with('/') {
            // Only fall back to ordered letters when no literal path matches.
            for (path, folded) in &self.paths {
                let mut chars = folded.chars();
                if query.chars().all(|c| chars.any(|p| p == c)) {
                    hits.push((0, path.len(), path));
                }
            }
        }
        if hits.is_empty() {
            return None;
        }
        if hits.len() > MAX_SUGGESTIONS {
            hits.select_nth_unstable(MAX_SUGGESTIONS);
            hits.truncate(MAX_SUGGESTIONS);
        }
        hits.sort_unstable();
        Some(
            hits.into_iter()
                .map(|(_, _, path)| (format!("@{base}{path}"), String::new()))
                .collect(),
        )
    }
}

fn rank(path: &str, query: &str) -> Option<u8> {
    if query.is_empty() || query.ends_with('/') {
        // Bare @ and a selected directory list only their immediate children.
        return (!path.strip_prefix(query)?.contains('/')).then_some(0);
    }
    let name = path.rsplit('/').next()?;
    if path == query || name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else if path.starts_with(query) {
        Some(3)
    } else if path.contains(query) {
        Some(4)
    } else {
        None
    }
}
