//! Indexing by use: a session that edits a file, or names a source file in a shell command, is
//! working in that file's project, so the project is indexed there and then.
//!
//! Asking instead failed: a repository worked in daily was raised to agents in a dozen sessions
//! over three weeks, in a list of thirty idle folders, and none passed the question on.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::{rel, under, Found, PROJECT_MARKERS};

pub struct InUse {
    root: PathBuf,
}

impl InUse {
    /// Index the project of a file just edited; what to tell the agent, or "".
    pub fn after_edit(root: &Path, file_path: &str) -> String {
        if file_path.is_empty() {
            return String::new();
        }
        Self::at(root).map(|workspace| workspace.index(vec![workspace.root.join(file_path)])).unwrap_or_default()
    }

    /// Index the projects of the source files a shell command names. A folder alone does not
    /// count: listing or deleting one is not working in it.
    pub fn after_command(root: &Path, command: &str) -> String {
        Self::at(root).map(|workspace| workspace.index(workspace.files_named(command))).unwrap_or_default()
    }

    /// Absolute, because hooks name files absolutely and the servers run with `--repo .`.
    fn at(root: &Path) -> Option<Self> {
        root.canonicalize().ok().map(|root| Self { root })
    }

    fn files_named(&self, command: &str) -> Vec<PathBuf> {
        let words: Vec<&str> = command
            .split(|c: char| c.is_whitespace() || "'\"`;|&()<>=,:".contains(c))
            .filter(|word| !word.is_empty())
            .collect();
        let entered = words.windows(2).filter(|pair| pair[0] == "cd").map(|pair| self.root.join(pair[1]));
        let bases: Vec<PathBuf> = std::iter::once(self.root.clone()).chain(entered).collect();
        words
            .iter()
            .filter(|word| Self::is_code(Path::new(word)))
            .flat_map(|word| bases.iter().map(move |base| base.join(word)))
            .filter(|path| path.is_file())
            .collect()
    }

    fn is_code(path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "wgsl") || quartz_ctx::parser::is_source_path(path)
    }

    fn index(&self, files: Vec<PathBuf>) -> String {
        let dirs: BTreeSet<String> = files.iter().filter_map(|file| self.project_of(file)).collect();
        if dirs.is_empty() {
            return String::new();
        }
        Self::notice(&self.add(&dirs).unwrap_or_default())
    }

    /// Append these projects as targets. Nothing for one that is listed, declined, a sample or a
    /// copy of listed code, or where the manifest wants to be asked.
    fn add(&self, dirs: &BTreeSet<String>) -> Result<Vec<Found>> {
        let Some(listed) = super::read_manifest(&self.root) else { return Ok(Vec::new()) };
        if ["ask", "off"].contains(&listed.auto_index.as_str()) {
            return Ok(Vec::new());
        }
        // Most edits are in listed projects: settle those without walking the workspace.
        let is_listed = |dir: &str| listed.targets.iter().any(|(target, _)| under(dir, target) || under(target, dir));
        let is_new = |dir: &String| !is_listed(dir) && !listed.is_ignored(dir) && !super::is_sample(dir);
        if !dirs.iter().any(is_new) {
            return Ok(Vec::new());
        }
        let projects = super::discover(&self.root);
        let used = projects.iter().filter(|project| {
            dirs.contains(&project.dir) && is_new(&project.dir) && !project.is_copy(&self.root, &projects, &listed)
        });
        let added = listed.with_code_folders(&self.root, used.cloned().collect(), &projects);
        if !added.is_empty() {
            super::write_manifest(&self.root, &super::with_targets(&listed, &added, true)?)?;
        }
        Ok(added)
    }

    /// The project folder a file belongs to: the nearest crate, or the outermost project of
    /// another language below it. None in hidden folders, build output and backups.
    fn project_of(&self, file: &Path) -> Option<String> {
        let file = file.canonicalize().ok()?;
        let mut dir = file.parent()?;
        let path = dir.strip_prefix(&self.root).ok()?;
        let is_set_aside = |part: &str| {
            part.starts_with('.')
                || quartz_ctx::parser::is_excluded_dir_name(part)
                || ["backup", "backups"].contains(&part.to_ascii_lowercase().as_str())
        };
        if path.components().any(|part| is_set_aside(&part.as_os_str().to_string_lossy())) {
            return None;
        }
        let mut other = None;
        while dir != self.root && dir.starts_with(&self.root) {
            if dir.join("Cargo.toml").is_file() && dir.join("src").is_dir() {
                return other.or_else(|| Some(rel(&self.root, dir)));
            }
            if PROJECT_MARKERS.iter().any(|marker| dir.join(marker).is_file()) {
                other = Some(rel(&self.root, dir));
            }
            if dir.join(".git").exists() {
                break;
            }
            dir = dir.parent()?;
        }
        other
    }

    fn notice(added: &[Found]) -> String {
        if added.is_empty() {
            return String::new();
        }
        let sources: Vec<&str> = added.iter().map(|found| found.source.as_str()).collect();
        format!(
            "[cortex] This session works in code that was not indexed, so it is now: {}. The next \
             cortex or quartz-ctx lookup serves it. Nothing to do or ask.",
            sources.join(", ")
        )
    }
}
