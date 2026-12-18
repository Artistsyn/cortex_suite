//! A crate's code in other languages: the tools, shaders and scripts beside its `src`.
//!
//! The crate's own target stays its `src`. Each folder holding other code becomes one more
//! target, so a nested project is never read twice and the owner's entries stay as written.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{is_sample, rel, under, Found};

pub(super) struct CodeFolders {
    crate_dir: String,
    /// Folders with a file of other code directly in them, relative to the workspace.
    holding: BTreeSet<String>,
    /// Projects inside the crate's folder, which have targets of their own.
    nested: BTreeSet<String>,
}

impl CodeFolders {
    /// The folders of `owner` worth a target, as projects to append.
    pub(super) fn of(root: &Path, owner: &Found, projects: &[Found]) -> Vec<Found> {
        let folders = Self::scan(root, &owner.dir, projects);
        let holding: Vec<&str> = folders.holding.iter().map(String::as_str).collect();
        let mut placed = Vec::new();
        folders.place(&owner.dir, &holding, &mut placed);
        placed
            .into_iter()
            .map(|dir| Found {
                name: format!("{} {}", owner.name, &dir[owner.dir.len() + 1..]),
                source: dir.clone(),
                marker: Some("other code".to_string()),
                repo: owner.repo.clone(),
                binary: false,
                dir,
            })
            .collect()
    }

    fn scan(root: &Path, crate_dir: &str, projects: &[Found]) -> Self {
        let nested: BTreeSet<String> =
            projects.iter().filter(|p| p.dir != crate_dir && under(&p.dir, crate_dir)).map(|p| p.dir.clone()).collect();
        let (base, own_src, pruned) = (root.to_path_buf(), format!("{crate_dir}/src"), nested.clone());
        let skip = crate_dir.len();
        let walk = ignore::WalkBuilder::new(root.join(crate_dir))
            .require_git(false)
            .filter_entry(move |entry| {
                if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return true;
                }
                let dir = rel(&base, entry.path());
                let name = entry.file_name().to_string_lossy();
                dir != own_src
                    && !pruned.contains(&dir)
                    && !quartz_ctx::parser::is_excluded_dir_name(&name)
                    && !is_sample(&dir[skip..])
            })
            .build();
        let holding = walk
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()) && Self::is_other_code(entry.path()))
            .filter_map(|entry| entry.path().parent().map(|dir| rel(root, dir)))
            .collect();
        Self { crate_dir: crate_dir.to_string(), holding, nested }
    }

    /// Code the servers read that is not Rust.
    fn is_other_code(path: &Path) -> bool {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("rs") | None => false,
            Some("wgsl") => true,
            Some(_) => quartz_ctx::parser::is_source_path(path),
        }
    }

    /// One target per branch below `dir`, as deep as its files share, split further where a
    /// nested project sits inside.
    fn place(&self, dir: &str, holding: &[&str], placed: &mut Vec<String>) {
        let mut branches: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for folder in holding.iter().filter(|folder| **folder != dir) {
            let below = folder[dir.len() + 1..].split('/').next().unwrap_or_default();
            branches.entry(below).or_default().push(folder);
        }
        for members in branches.values() {
            let shared = Self::shared_parent(members);
            if self.nested.iter().any(|project| under(project, &shared)) {
                self.place(&shared, members, placed);
            } else {
                placed.push(shared);
            }
        }
        debug_assert!(placed.iter().all(|folder| under(folder, &self.crate_dir)));
    }

    fn shared_parent(folders: &[&str]) -> String {
        let mut shared: Vec<&str> = folders.first().map(|folder| folder.split('/').collect()).unwrap_or_default();
        for folder in folders {
            let same = shared.iter().zip(folder.split('/')).take_while(|(kept, part)| *kept == part).count();
            shared.truncate(same);
        }
        shared.join("/")
    }
}
