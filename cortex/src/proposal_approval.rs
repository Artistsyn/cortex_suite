//! Approving a review-queue proposal commits it to the store.
//!
//! Approval used to flip the status column and store nothing (proposals 1323,
//! 1324 and 1325, approved 09-20, reached no table). An approval now goes
//! through `closeout::commit_one`, the path and gates captured markers use,
//! and the status is written only once the entry exists; the row's evidence
//! then names the entry as `stored_as`.

use std::path::Path;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use rusqlite::params;

use crate::closeout::{self, CommitOutcome};
use crate::markers::{self, KnowledgeMarker};
use crate::memory::Store;

/// One review-queue row, as approval reads it.
pub struct QueuedProposal {
    pub id: i64,
    pub kind: String,
    pub text: String,
    pub status: String,
    stored_as: Option<String>,
}

/// What approving a proposal did.
pub enum Approval {
    /// The entry is in the store at `target` (`ap:12`, `pattern:7`, `prefs.toml`).
    Stored { target: String, notes: Vec<String> },
    /// The type has no store entry, so only the decision was recorded.
    DecisionOnly,
}

/// Plain proposal text split for an entry: the lead (description or note),
/// the `wrong:`/`correct:` body, and any `tags:` line.
struct ProposalText {
    lead: String,
    body: String,
    tags: Vec<String>,
}

impl QueuedProposal {
    pub fn load(store: &Store, id: i64) -> Result<Self> {
        store
            .conn()
            .query_row(
                "SELECT id, proposal_type, proposed_text, status,
                        CASE WHEN json_valid(evidence) THEN json_extract(evidence, '$.stored_as') END
                 FROM proposals WHERE id = ?1",
                params![id],
                |r| {
                    Ok(Self {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        text: r.get(2)?,
                        status: r.get(3)?,
                        stored_as: r.get(4)?,
                    })
                },
            )
            .with_context(|| format!("no proposal with id {id}"))
    }

    /// Pending, or approved before approval stored anything and not stored since.
    pub fn is_open(&self) -> bool {
        self.status == "pending" || (self.status == "approved" && self.stored_as.is_none() && self.has_entry_kind())
    }

    fn has_entry_kind(&self) -> bool {
        matches!(self.kind.as_str(), "anti_pattern" | "pref_note" | "pattern")
    }

    /// The entry the row describes. An explicit `[CORTEX-AP]`, `[CORTEX-PATTERN]`
    /// or `[CORTEX-PREFS-NOTE]` marker in the text wins, since a reviewer wrote
    /// it; otherwise the plain text is read by the row's type.
    pub fn to_marker(&self) -> Option<KnowledgeMarker> {
        let explicit = markers::parse_markers(&self.text).into_iter().find(|m| {
            matches!(
                m,
                KnowledgeMarker::AntiPattern { .. } | KnowledgeMarker::Pattern { .. } | KnowledgeMarker::PrefsNote { .. }
            )
        });
        if explicit.is_some() {
            return explicit;
        }
        let text = ProposalText::parse(&self.text);
        match self.kind.as_str() {
            "anti_pattern" => Some(text.to_anti_pattern()),
            "pref_note" => Some(text.to_prefs_note()),
            "pattern" => Some(text.to_pattern()),
            _ => None,
        }
    }

    /// Commit the entry, then record the approval. A refused entry leaves the
    /// row as it was, so it can be edited and approved again.
    pub fn approve(&self, store: &Store, prefs_path: Option<&Path>) -> Result<Approval> {
        if !self.is_open() {
            bail!("proposal {} is {} and already settled", self.id, self.status);
        }
        let Some(marker) = self.to_marker() else {
            self.record_approval(store, None)?;
            return Ok(Approval::DecisionOnly);
        };
        let session = format!("proposal-{}", self.id);
        let evidence = format!("proposal {} approved", self.id);
        let outcome =
            closeout::commit_one(store, &session, &marker, "", prefs_path, "approved", &evidence, true, Some(Utc::now()));
        let (target, notes) = match outcome {
            CommitOutcome::Committed { target, merged } => (target, merged),
            CommitOutcome::Updated { target, replaced } => (target, vec![format!("replaces {replaced} (same name, new text)")]),
            CommitOutcome::Known => (
                closeout::entry_target(store, &marker),
                vec!["already in the store (an equal or restated entry); nothing new written".to_string()],
            ),
            CommitOutcome::Refused(reason) => bail!(
                "proposal {} not stored and left {}: {reason}. Edit its text (a `wrong:` and a `correct:` line, \
                 or a [CORTEX-*] marker) and approve again",
                self.id,
                self.status
            ),
        };
        self.record_approval(store, Some(&target))?;
        Ok(Approval::Stored { target: Approval::short_ref(&target), notes })
    }

    /// Reject a pending row, keeping the reason in its evidence.
    pub fn reject(&self, store: &Store, reason: Option<&str>) -> Result<()> {
        if self.status != "pending" {
            bail!("proposal {} is {}, not pending", self.id, self.status);
        }
        store.conn().execute(
            "UPDATE proposals SET status = 'rejected', reviewed_at = ?2, rejected_at = ?2,
                 evidence = CASE WHEN ?3 IS NULL THEN evidence ELSE json_set(
                     CASE WHEN json_valid(evidence) THEN evidence ELSE json_object('raw', evidence) END,
                     '$.rejected_reason', ?3) END
             WHERE id = ?1",
            params![self.id, Utc::now().timestamp(), reason],
        )?;
        Ok(())
    }

    fn record_approval(&self, store: &Store, target: Option<&str>) -> Result<()> {
        let now = Utc::now().timestamp();
        store.conn().execute(
            "UPDATE proposals SET status = 'approved', reviewed_at = COALESCE(reviewed_at, ?2), committed_at = ?2,
                 evidence = CASE WHEN ?3 IS NULL THEN evidence ELSE json_set(
                     CASE WHEN json_valid(evidence) THEN evidence ELSE json_object('raw', evidence) END,
                     '$.stored_as', ?3) END
             WHERE id = ?1",
            params![self.id, now, target],
        )?;
        Ok(())
    }
}

impl Approval {
    /// `anti_patterns:12` as `ap:12` and `patterns:7` as `pattern:7`, the forms
    /// `knowledge undo` and `supersede` take.
    fn short_ref(target: &str) -> String {
        match target.split_once(':') {
            Some(("anti_patterns", id)) => format!("ap:{id}"),
            Some(("patterns", id)) => format!("pattern:{id}"),
            _ => target.to_string(),
        }
    }
}

impl ProposalText {
    fn parse(text: &str) -> Self {
        let mut tags = Vec::new();
        let mut lines = Vec::new();
        for line in text.lines() {
            match line.trim().strip_prefix("tags:").or_else(|| line.trim().strip_prefix("Tags:")) {
                Some(list) => tags.extend(list.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from)),
                None => lines.push(line),
            }
        }
        let is_split_line = |line: &&str| {
            let lower = line.trim_start().to_lowercase();
            lower.starts_with("wrong:") || lower.starts_with("correct:")
        };
        // Without a wrong/correct split the lead is the first paragraph.
        let lead_end = lines
            .iter()
            .position(|line| is_split_line(line))
            .or_else(|| lines.iter().position(|line| line.trim().is_empty()))
            .unwrap_or(lines.len());
        let lead = lines[..lead_end].iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        let body = lines[lead_end..].join("\n").trim().to_string();
        Self { lead, body, tags }
    }

    fn to_anti_pattern(&self) -> KnowledgeMarker {
        let (wrong, correct) = markers::parse_wrong_correct(&self.body);
        KnowledgeMarker::AntiPattern { description: self.lead.clone(), wrong, correct, tags: self.tags.clone() }
    }

    fn to_prefs_note(&self) -> KnowledgeMarker {
        let body = format!("{} {}", self.lead, self.body).split_whitespace().collect::<Vec<_>>().join(" ");
        KnowledgeMarker::PrefsNote { body, tags: self.tags.clone() }
    }

    fn to_pattern(&self) -> KnowledgeMarker {
        KnowledgeMarker::Pattern {
            name: self.lead.clone(),
            intent: self.lead.clone(),
            body: self.body.clone(),
            trust: "annotated".to_string(),
            kind: String::new(),
            uses: Vec::new(),
            tags: self.tags.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::memory::Store;
    use crate::test_support::TempDir;

    fn temp_db(name: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new(name).expect("temp dir");
        let path = dir.join("memory.db");
        // Opening creates the schema and a prefs.toml beside the database.
        drop(Store::open(&path).expect("store"));
        (dir, path)
    }

    fn queue(db: &Path, kind: &str, hash: &str, text: &str, status: &str) -> i64 {
        let store = Store::open(db).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO proposals (proposal_type, content_hash, target_file, proposed_text, evidence, status)
                 VALUES (?1, ?2, 'user-correction', ?3, '{\"challenge_id\":1}', ?4)",
                rusqlite::params![kind, hash, text, status],
            )
            .unwrap();
        store.conn().last_insert_rowid()
    }

    fn status_of(db: &Path, id: i64) -> (String, Option<String>) {
        let store = Store::open(db).unwrap();
        store
            .conn()
            .query_row(
                "SELECT status, json_extract(evidence, '$.stored_as') FROM proposals WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn stored_ap(db: &Path, description: &str) -> Option<(String, String, String)> {
        let store = Store::open(db).unwrap();
        store
            .conn()
            .query_row(
                "SELECT wrong, correct, tags FROM anti_patterns WHERE description = ?1",
                [description],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
    }

    /// The 09-20 failure: three approved proposals and none of them stored.
    #[test]
    fn approving_an_anti_pattern_proposal_stores_it_with_its_split_and_tags() {
        let (_dir, db) = temp_db("approve_ap");
        let text = "Approving a proposal stores nothing in memory\n\
                    wrong: proposal-approve only flipped the status column\n\
                    correct: commit the entry first, then record the status\n\
                    tags: proposals, review queue, approve";
        let id = queue(&db, "anti_pattern", "t-ap", text, "pending");

        crate::run_proposal_decision(id, "approved", None, &db).unwrap();

        let (wrong, correct, tags) = stored_ap(&db, "Approving a proposal stores nothing in memory")
            .expect("the approved anti-pattern is in anti_patterns");
        assert_eq!(wrong, "proposal-approve only flipped the status column");
        assert_eq!(correct, "commit the entry first, then record the status");
        assert!(tags.contains("review queue"), "tags kept: {tags}");
        let (status, stored_as) = status_of(&db, id);
        assert_eq!(status, "approved");
        assert!(stored_as.is_some_and(|s| s.starts_with("anti_patterns:")));
    }

    #[test]
    fn approving_a_pref_note_proposal_appends_it_to_prefs() {
        let (dir, db) = temp_db("approve_pref");
        let id = queue(&db, "pref_note", "t-pref", "The editor has no AO map authoring path.", "pending");

        crate::run_proposal_decision(id, "approved", None, &db).unwrap();

        let prefs = crate::prefs::load(&dir.join("prefs.toml")).unwrap();
        assert!(
            prefs.project.notes.iter().any(|n| n.starts_with("The editor has no AO map authoring path.")),
            "note missing from prefs.toml: {:?}",
            prefs.project.notes
        );
        assert_eq!(status_of(&db, id).0, "approved");
    }

    #[test]
    fn an_explicit_pattern_marker_in_the_text_is_stored_as_a_pattern() {
        let (_dir, db) = temp_db("approve_pattern");
        let text = "[CORTEX-PATTERN: name=\"Old notes advise\" intent=\"Re-measure before a note rules anything out\" kind=\"policy\" tags=\"old notes,policy\"]\n\
                    Treat a stored verdict as a hypothesis about the code as it was.\n\
                    [/CORTEX-PATTERN]";
        let id = queue(&db, "anti_pattern", "t-pat", text, "pending");

        crate::run_proposal_decision(id, "approved", None, &db).unwrap();

        let store = Store::open(&db).unwrap();
        let kind: String = store
            .conn()
            .query_row("SELECT kind FROM patterns WHERE name = 'Old notes advise'", [], |r| r.get(0))
            .expect("the pattern is in patterns");
        assert_eq!(kind, "policy");
        assert!(status_of(&db, id).1.is_some_and(|s| s.starts_with("patterns:")));
    }

    /// A trap without a remedy is refused, as a marker without one is, and the
    /// proposal stays in the queue to be edited.
    #[test]
    fn a_proposal_with_no_remedy_is_refused_and_stays_pending() {
        let (_dir, db) = temp_db("approve_refused");
        let id = queue(&db, "anti_pattern", "t-bare", "Something went wrong.\n\nThe agent was corrected.", "pending");

        let refused = crate::run_proposal_decision(id, "approved", None, &db);

        assert!(refused.is_err(), "a trap with no correct: line must not be stored");
        assert_eq!(status_of(&db, id).0, "pending");
    }

    /// Rows approved before approval stored anything can be committed now.
    #[test]
    fn an_approved_row_never_stored_can_be_approved_again_and_is_stored() {
        let (_dir, db) = temp_db("approve_backfill");
        let text = "Quoted figures came from training data\nwrong: recalled numbers\ncorrect: cite the vendor doc";
        let id = queue(&db, "anti_pattern", "t-old", text, "approved");

        crate::run_proposal_decision(id, "approved", None, &db).unwrap();

        assert!(stored_ap(&db, "Quoted figures came from training data").is_some());
        assert!(crate::run_proposal_decision(id, "approved", None, &db).is_err(), "a stored row is done");
    }
}
