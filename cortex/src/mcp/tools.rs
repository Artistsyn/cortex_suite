use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::cache::{render_with_session, sha256_hex, SessionRegistry};
use crate::git;
use crate::graph;
use crate::memory::Store;
use crate::model::{CodeUnit, PendingObservation};
use crate::planner::{build_context_packet_with, render_packet};
use crate::search::{hybrid_search, keyword_search};

pub fn dispatch(
    tool: &str,
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    sessions: &SessionRegistry,
    session_id: &str,
    repo_root: &Path,
    prefs_summary: &str,
) -> Result<Value, String> {
    let text = match tool {
        "semantic_search"      => tool_semantic_search(args, store, units, sessions, session_id),
        "get_item"             => tool_get_item(args, store, units, sessions, session_id),
        "get_syntax"           => tool_get_syntax(args, store, units, session_id),
        "get_usage_examples"   => tool_get_usage_examples(args, store, units, session_id),
        "get_helper"           => tool_get_helper(args, store, units, session_id),
        "get_context"          => tool_get_context(args, store, units, repo_root, prefs_summary, session_id),
        "get_delta"            => tool_get_delta(args, store, repo_root),
        "query_graph"          => tool_query_graph(args, store, session_id),
        "explain_dependency_path" => tool_explain_dependency_path(args, store, session_id),
        "get_preferences"      => tool_get_preferences(args, store, prefs_summary, session_id),
        "simulate_change"      => tool_simulate_change(args, store, session_id),
        "recall"               => tool_recall(args, store, units, sessions, session_id),
        "list_patterns"        => tool_list_patterns(args, store, session_id),
        "get_anti_patterns"    => tool_get_anti_patterns(args, store, session_id),
        "suggest_pattern"      => tool_suggest_pattern(args, store),
        "list_all"             => tool_list_all(args, units),
        // Phase 0B: protocol session management tools.
        "begin_protocol_session" => tool_begin_protocol_session(args, store, session_id),
        "get_session_health"     => tool_get_session_health(store, session_id, repo_root),
        // Phase 0C/0D: knowledge capture tools.
        "flush_knowledge_markers" => tool_flush_knowledge_markers(args, store, session_id, repo_root),
        "closeout_session"        => tool_closeout_session(args, store, session_id, repo_root),
        // Phase 1: skill proposal tool.
        "propose_skill"           => tool_propose_skill(args, store, session_id, repo_root),
        // Lossless output compaction: post-processes output the agent already
        // obtained through the normal (permissioned) Bash path. No execution.
        "compact_output"          => tool_compact_output(args, store, session_id, repo_root),
        "edit_guard"              => tool_edit_guard(args, store, session_id, repo_root),
        "note_challenge"          => tool_note_challenge(args, store, session_id, repo_root),
        "index_sources"           => tool_index_sources(args, repo_root),
        "capture_markers"         => tool_capture_markers(args, store, repo_root),
        "restore_after_compact"   => tool_restore_after_compact(args, store, repo_root),
        "resolve_pair"            => tool_resolve_pair(args, store),
        "loop_queue"              => crate::maintenance::queue(store, repo_root).map_err(|e| e.to_string()),
        "loop_judge"              => tool_loop_judge(args, store, repo_root),
        "loop_digest"             => crate::maintenance::digest(store, repo_root, crate::scoreboard::transcripts_dir_for(repo_root))
                                        .map_err(|e| e.to_string()),
        "settle_dispute"          => tool_settle_dispute(args, store),
        "resolve_challenge"       => tool_resolve_challenge(args, store),
        "get_walls"               => tool_get_walls(args, store),
        "record_wall"             => tool_record_wall(args, store),
        "update_wall"             => tool_update_wall(args, store),
        "set_checkpoint"          => tool_set_checkpoint(args, store, session_id),
        "get_checkpoint"          => tool_get_checkpoint(args, store, session_id),
        "list_memory_handles"     => tool_list_memory_handles(store),
        "expand_memory"           => tool_expand_memory(args, store),
        other                  => Err(format!("unknown tool: {other}")),
    }?;

    Ok(json!({ "content": [{ "type": "text", "text": text }] }))
}

/// The hook tools, callable without an MCP server. `cortex hook` runs them in
/// a fresh process per event, because VS Code's agent hooks run commands and
/// cannot call an MCP tool. Same functions, so the same caps, dedupe,
/// redaction and delivery rules apply whichever way a hook arrives.
pub(crate) fn run_hook_tool(
    tool: &str,
    args: &Value,
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    match tool {
        "compact_output" => tool_compact_output(args, store, session_id, repo_root),
        "edit_guard" => tool_edit_guard(args, store, session_id, repo_root),
        "note_challenge" => tool_note_challenge(args, store, session_id, repo_root),
        "capture_markers" => tool_capture_markers(args, store, repo_root),
        "restore_after_compact" => tool_restore_after_compact(args, store, repo_root),
        other => Err(format!("not a hook tool: {other}")),
    }
}

// ── user corrections ────────────────────────────────────────────────────────

/// Note a challenge, and — only when one fires — say the one thing the agent
/// needs to hear.
///
/// The returned text is injected into the conversation by the UserPromptSubmit
/// hook, so it has to earn its place. It is empty for almost every message. When
/// it is not, it is deliberately a reminder to *check*, not a reminder to record:
/// the failure this guards against is settling an argument from memory of the
/// argument.
fn tool_note_challenge(
    args: &Value,
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    let prompt = args["prompt"].as_str().unwrap_or("");
    if prompt.is_empty() {
        return Ok(String::new());
    }
    // An uninterpolated template arrives as the literal `${prompt}`. Silence
    // here would look exactly like "no challenges were ever raised" — the
    // failure mode this project keeps shipping. Say it out loud instead.
    if prompt.trim_start().starts_with("${") {
        return Ok(format!(
            "[cortex] note_challenge received an uninterpolated template ({}). \
             The UserPromptSubmit hook is installed but its input variable is wrong, \
             so no correction will ever be recorded. Fix the `input` mapping in \
             .claude/settings.local.json.",
            prompt.trim()
        ));
    }
    // The agent noting a dispute itself. When the cues would have fired, it is
    // an ordinary challenge; when they would not, it is a MISS -- the label cue
    // tuning learns from -- and the agent still gets the procedure.
    let from_agent = args.get("source").and_then(Value::as_str) == Some("agent");
    if from_agent && crate::corrections::detect(prompt).is_none() {
        let limit = args.get("limit").and_then(Value::as_bool).unwrap_or(false);
        return match crate::corrections::note_missed(store, session_id, prompt, limit) {
            Ok(Some((id, _))) if limit => Ok(format!(
                "[cortex] Recorded as challenge {id}, a limit dispute the hook's cues missed.\n\n{}",
                limit_audit(store, id, prompt)
            )),
            Ok(Some((id, _))) => Ok(format!(
                "[cortex] Recorded as challenge {id}, a dispute the hook's cues missed. Settle it by \
                 CHECKING, then call resolve_challenge(id={id}, ...)."
            )),
            Ok(None) => Ok("[cortex] Already noted in this session.".into()),
            Err(e) => Err(e.to_string()),
        };
    }
    let outcome = crate::corrections::note_with_cue(store, session_id, prompt);
    // Beat before branching: the heartbeat is about the HOOK running, and it
    // must be recorded on the silent path too — that is the only path there is,
    // almost always. The agent's own calls are not the hook running.
    if !from_agent {
        let _ = crate::corrections::beat(store, matches!(outcome, Ok(Some(_))));
    }

    // Pairs opened since the last prompt: the author hears while they still
    // know why they wrote the new entry. New code on disk rides the same
    // channel - the prompt hook is the one place every session passes through
    // and can be heard from (SessionStart's mcp_tool hooks are skipped at launch).
    let notices = if from_agent {
        String::new()
    } else {
        let parts = [crate::reconcile::pending_notices(store), crate::sources::prompt_notice(store, session_id, repo_root)];
        parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
    };
    let with_notices = |text: String| -> String {
        match (text.is_empty(), notices.is_empty()) {
            (_, true) => text,
            (true, false) => notices.clone(),
            (false, false) => format!("{text}\n\n{notices}"),
        }
    };
    match outcome {
        // A pushback against a limit gets the procedure, not just a reminder:
        // the user has been the only thing catching limits that did not hold,
        // and a bare "are you sure?" flips right answers as often as wrong ones.
        Ok(Some((id, cue))) if crate::corrections::is_limit_cue(cue) => {
            Ok(with_notices(limit_audit(store, id, prompt)))
        }
        Ok(Some((id, _))) => Ok(with_notices(format!(
            "[cortex] That reads as a challenge to something you said. Settle it by \
             CHECKING — run the command, read the file — not from memory of the \
             exchange, then call resolve_challenge(id={id}, ...). If it never gets \
             settled, `unresolved` is the honest answer and stores nothing."
        ))),
        // Already noted, or not a challenge. Both are silent.
        Ok(None) => Ok(with_notices(String::new())),
        // A logging failure must never block the user's message.
        Err(_) => Ok(with_notices(String::new())),
    }
}

/// Capture the knowledge markers written since the last capture of a
/// transcript (plan L1). Called by the Stop and PreCompact hooks, which can
/// neither take context nor be allowed to block a turn, so a hook call always
/// answers with nothing; what happened is in `loop_changes`, the heartbeat, and
/// `loop.capture_error` when something is wrong. Called directly, it reports.
/// Record the user's answer about code the manifest does not list: `add` to
/// index it, `ignore` to stop asking. With neither, report what is unlisted.
fn tool_index_sources(args: &Value, repo_root: &Path) -> Result<String, String> {
    let list = |k: &str| -> Vec<String> {
        args.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let (add, ignore) = (list("add"), list("ignore"));
    let mut lines = Vec::new();
    if !add.is_empty() {
        let (added, unmatched) = crate::sources::add(repo_root, &add).map_err(|e| format!("{e:#}"))?;
        for f in &added {
            lines.push(format!("now indexing {} ({})", f.source, f.name));
        }
        for p in &unmatched {
            lines.push(format!("no unindexed project under {p}"));
        }
        if !added.is_empty() {
            lines.push("cortex and quartz-ctx serve them from the next lookup.".into());
        }
    }
    if !ignore.is_empty() {
        let new = crate::sources::ignore(repo_root, &ignore).map_err(|e| format!("{e:#}"))?;
        for p in &new {
            lines.push(format!("no longer asking about {p}"));
        }
        if new.is_empty() {
            lines.push("already ignored".into());
        }
    }
    if add.is_empty() && ignore.is_empty() {
        let s = crate::sources::sweep(repo_root, false).map_err(|e| format!("{e:#}"))?;
        lines.push(crate::sources::report(&s));
    }
    Ok(lines.join("\n"))
}

fn tool_capture_markers(args: &Value, store: &Store, repo_root: &Path) -> Result<String, String> {
    let raw = args["transcript_path"].as_str().unwrap_or("");
    let from_hook = args.get("hook_event_name").and_then(Value::as_str).is_some_and(|e| !e.is_empty());
    let path = match crate::capture::checked_transcript(raw) {
        Ok(p) => p,
        Err(e) => {
            let _ = crate::corrections::beat_named(store, "capture_markers", false);
            let _ = store.set_meta("loop.capture_error", &e.to_string());
            return Ok(if from_hook { String::new() } else { e.to_string() });
        }
    };
    let prefs = repo_root.join(".cortex").join("prefs.toml");
    let prefs = prefs.exists().then_some(prefs.as_path());
    let mut reports = Vec::new();
    let mut found = 0usize;
    match crate::capture::capture(store, &path, prefs) {
        Ok(c) => {
            found += c.markers;
            reports.push(c.summary());
            let _ = store.set_meta("loop.capture_error", "");
        }
        Err(e) => {
            let _ = store.set_meta("loop.capture_error", &e.to_string());
            reports.push(format!("capture failed: {e}"));
        }
    }
    if from_hook {
        // The unread end of sessions that have since ended.
        for c in crate::capture::sweep_tails(store, prefs, &path) {
            found += c.markers;
            reports.push(c.summary());
        }
    }
    let _ = crate::corrections::beat_named(store, "capture_markers", found > 0);
    if from_hook {
        return Ok(String::new());
    }
    let text: Vec<String> = reports.into_iter().filter(|r| !r.is_empty()).collect();
    Ok(if text.is_empty() { "no new markers".into() } else { text.join("\n") })
}

/// Put back what a compaction's summary blurs, read from the transcript
/// (src/restore.rs). Installed as the SessionStart hook with the `compact`
/// matcher, which gets the block as additionalContext; called directly, it
/// answers with the block.
fn tool_restore_after_compact(args: &Value, store: &Store, repo_root: &Path) -> Result<String, String> {
    let raw = args["transcript_path"].as_str().unwrap_or("");
    let from_hook = args.get("hook_event_name").and_then(Value::as_str).is_some_and(|e| !e.is_empty());
    let quiet = |msg: String| -> Result<String, String> {
        let _ = crate::corrections::beat_named(store, "restore_after_compact", false);
        Ok(if from_hook { String::new() } else { msg })
    };
    let path = match crate::capture::checked_transcript(raw) {
        Ok(p) => p,
        Err(e) => return quiet(e.to_string()),
    };
    let st = match crate::restore::from_transcript(&path) {
        Ok(st) if !st.is_empty() => st,
        Ok(_) => return quiet("nothing to restore: the segment before the compaction is empty".into()),
        Err(e) => return quiet(format!("could not read the transcript: {e}")),
    };
    let text = crate::restore::render(&st, Some(repo_root), crate::restore::BUDGET);
    // Kept as a checkpoint too, so get_checkpoint(scope="any") finds it after
    // a restart.
    let clip = |s: &str, n: usize| -> String { s.chars().take(n).collect() };
    let cp = crate::model::Checkpoint {
        id: None,
        objective: st.requests.last().map(|r| clip(r, 500)).unwrap_or_default(),
        verified_evidence: st.green.join("; "),
        remaining_gaps: st
            .failing
            .iter()
            .map(|(c, e)| format!("{c}: {}", e.lines().last().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("; "),
        next_action: clip(&st.last_note, 500),
        prohibited_repetition: String::new(),
        session_id: Some(crate::capture::session_key_for(&path)),
        version: 0, // computed by DB
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let _ = store.insert_checkpoint(&cp);
    let _ = crate::corrections::beat_named(store, "restore_after_compact", true);
    if from_hook {
        return Ok(json!({
            "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": text }
        })
        .to_string());
    }
    Ok(text)
}

fn kind_arg(args: &Value) -> Result<&str, String> {
    match args.get("kind").and_then(Value::as_str).unwrap_or("anti_patterns") {
        "anti_patterns" | "ap" | "anti_pattern" => Ok("anti_patterns"),
        "patterns" | "pattern" => Ok("patterns"),
        other => Err(format!("unknown kind `{other}` (anti_patterns or patterns)")),
    }
}

/// Say what two entries that read alike are to each other (plan L2).
fn tool_resolve_pair(args: &Value, store: &Store) -> Result<String, String> {
    let kind = kind_arg(args)?;
    let new_id = args["new_id"].as_i64().ok_or("missing `new_id`")?;
    let old_id = args["old_id"].as_i64().ok_or("missing `old_id`")?;
    let verdict = args["verdict"].as_str().ok_or("missing `verdict`")?;
    let winner = args.get("winner").and_then(Value::as_i64);
    let fact = args.get("fact").and_then(Value::as_str).filter(|f| !f.trim().is_empty());
    crate::reconcile::resolve_pair(store, kind, new_id, old_id, verdict, winner, fact).map_err(|e| e.to_string())
}

/// The maintenance judge's answers: [{item, verdict}, ...].
fn tool_loop_judge(args: &Value, store: &Store, repo_root: &Path) -> Result<String, String> {
    let answers: Vec<(i64, String)> = args
        .get("answers")
        .and_then(Value::as_array)
        .ok_or("missing `answers`: [{\"item\": <n>, \"verdict\": \"duplicate|refinement|conflict|compatible\"}]")?
        .iter()
        .filter_map(|a| Some((a.get("item")?.as_i64()?, a.get("verdict")?.as_str()?.to_string())))
        .collect();
    let proposals: Vec<(i64, Vec<(String, String)>)> = args
        .get("proposals")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let cues = p
                .get("cues")?
                .as_array()?
                .iter()
                .filter_map(|c| Some((c.get("list")?.as_str()?.to_string(), c.get("text")?.as_str()?.to_string())))
                .collect();
            Some((p.get("item")?.as_i64()?, cues))
        })
        .collect();
    crate::maintenance::judge_with_proposals(store, repo_root, &answers, &proposals).map_err(|e| e.to_string())
}

/// Settle the disputes on an entry with a fact.
fn tool_settle_dispute(args: &Value, store: &Store) -> Result<String, String> {
    let kind = kind_arg(args)?;
    let id = args["id"].as_i64().ok_or("missing `id`")?;
    let verdict = args["verdict"].as_str().ok_or("missing `verdict`")?;
    let fact = args["fact"].as_str().ok_or("missing `fact`: a measurement, or a dated vendor-doc or paper")?;
    crate::reconcile::settle_dispute(store, kind, id, verdict, fact).map_err(|e| e.to_string())
}

fn tool_resolve_challenge(args: &Value, store: &Store) -> Result<String, String> {
    let id = args["id"].as_i64().ok_or("missing `id`")?;
    let raw = args["verdict"].as_str().ok_or("missing `verdict`")?;
    let verdict = crate::corrections::Verdict::parse(raw).ok_or_else(|| {
        format!("unknown verdict `{raw}` — use user_right, agent_right, mixed, unresolved, or not_a_challenge")
    })?;
    let subject = args["subject"].as_str().unwrap_or("").trim();
    let evidence = args["evidence"].as_str().unwrap_or("");

    if subject.is_empty() {
        return Err("missing `subject` — state in one sentence what is actually true".into());
    }
    // A settled dispute about a limit belongs in the wall ledger, or the next
    // session meets the same limit with nothing but the old verdict.
    let wall_id = args.get("wall_id").and_then(|v| v.as_i64());
    let is_limit = crate::corrections::cue_of(store, id)
        .map_err(|e| e.to_string())?
        .as_deref()
        .map(crate::corrections::is_limit_cue)
        .unwrap_or(false);
    let settles_a_limit = !matches!(
        verdict,
        crate::corrections::Verdict::Unresolved | crate::corrections::Verdict::NotAChallenge
    );
    if is_limit && settles_a_limit && wall_id.is_none() {
        return Err(format!(
            "challenge {id} disputes a limit. Put it in the wall ledger first: \
             record_wall(claim=<the limit as it was stated>, provenance=<whose limit>, \
             evidence=[...], cheapest_test=...) or update_wall(id=<an existing wall>, ...), \
             then pass wall_id here.{}",
            matching_walls_hint(store, subject)
        ));
    }
    if let Some(w) = wall_id {
        if crate::walls::get(store, w).map_err(|e| e.to_string())?.is_none() {
            return Err(format!("no wall #{w}; record it with record_wall first"));
        }
    }
    let settled = crate::corrections::resolve(store, id, verdict, subject, evidence)
        .map_err(|e| e.to_string())?;
    // The entry the challenge proved wrong, if the agent names it: disputed
    // until a fact settles it, so the next session meets the warning.
    let settled = match (verdict, args.get("entry").and_then(Value::as_str)) {
        (crate::corrections::Verdict::UserRight, Some(entry)) => match crate::loop_ledger::parse_entry_ref(entry) {
            Some((kind, eid)) => {
                crate::reconcile::raise_dispute(
                    store,
                    kind,
                    eid,
                    &format!("challenge #{id} was settled against it: {subject}"),
                    "challenge",
                )
                .map_err(|e| e.to_string())?;
                format!("{settled} {entry} is now served as disputed until a fact settles it.")
            }
            None => return Err(format!("`entry` must look like ap:<id> or pattern:<id>, got `{entry}`")),
        },
        _ => settled,
    };
    match wall_id {
        Some(w) => {
            crate::walls::link_challenge(store, w, id).map_err(|e| e.to_string())?;
            Ok(format!("{settled} Linked to wall #{w}."))
        }
        None => Ok(settled),
    }
}

// ── walls ───────────────────────────────────────────────────────────────────

/// At most this many walls ride along with get_context and get_anti_patterns.
const WALLS_IN_CONTEXT: usize = 3;
/// Hard cap on that section, so the ledger can grow without growing every
/// pre-code check.
const WALLS_SECTION_CAP: usize = 1_800;

/// Open walls first: they are the invitations. Then held, then moved.
fn wall_rank(w: &crate::walls::Wall) -> u8 {
    match w.status.as_str() {
        "open" => 0,
        "holds" => 1,
        _ => 2,
    }
}

/// Live walls that share enough of `hint`, best match first.
fn walls_for_hint(store: &Store, hint: &str, min_score: Option<usize>) -> Vec<crate::walls::Wall> {
    let tokens = hint_tokens(hint);
    if tokens.is_empty() {
        return Vec::new();
    }
    let threshold = min_score.unwrap_or_else(|| hint_expand_threshold(&tokens));
    let mut scored: Vec<(usize, crate::walls::Wall)> = crate::walls::all(store)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.status != "retired")
        .map(|w| (text_hint_score(&crate::walls::haystack(&w), &tokens), w))
        .filter(|(s, _)| *s >= threshold)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(wall_rank(&a.1).cmp(&wall_rank(&b.1))));
    scored.into_iter().map(|(_, w)| w).collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// The walls a task touches, for get_context and get_anti_patterns: each one
/// line with its status, whose limit it is, and its open edge, plus the
/// project's own base rate. Empty when nothing matches.
fn walls_section(store: &Store, hint: &str) -> String {
    let hits = walls_for_hint(store, hint, None);
    if hits.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n## Walls on record\n");
    let rate = crate::walls::base_rate_line(store);
    if !rate.is_empty() {
        s.push_str(&rate);
        s.push('\n');
    }
    for w in hits.iter().take(WALLS_IN_CONTEXT) {
        s.push_str("  ");
        s.push_str(&crate::walls::render_line(w));
        s.push('\n');
    }
    if hits.len() > WALLS_IN_CONTEXT {
        s.push_str(&format!(
            "  (+{} more: get_walls(hint=...))\n",
            hits.len() - WALLS_IN_CONTEXT
        ));
    }
    // Open walls a short test would settle: worth running before arguing.
    let cheap: Vec<String> = hits
        .iter()
        .filter(|w| crate::walls::is_cheap_shot(w))
        .take(2)
        .map(|w| {
            let m = crate::walls::estimate_minutes(&w.cheapest_test).unwrap_or(0);
            format!("#{} (~{m} min)", w.id)
        })
        .collect();
    if !cheap.is_empty() {
        s.push_str(&format!("  Cheap to settle now: {}.\n", cheap.join(", ")));
    }
    clip_chars(&s, WALLS_SECTION_CAP)
}

/// Walls bound to packages that just changed, each pushed once per session:
/// a version-bound limit may have moved with the version, and nothing else
/// would reopen it.
fn wall_revisits(store: &Store, session_id: &str, what: &str, names: &[String]) -> Option<String> {
    let bound = crate::walls::bound_to_packages(store, names).ok()?;
    let mut lines = Vec::new();
    for (package, w) in bound {
        let text = format!(
            "[cortex] {what} changes `{package}`, and wall #{id} is bound to it:\n  {}\n  \
             The limit may have moved with the version. Re-check it, then \
             update_wall(id={id}, ...) with what you find.",
            crate::walls::render_line(&w),
            id = w.id
        );
        if store
            .record_push(session_id, "wall_revisit", &w.id.to_string(), None, text.len())
            .unwrap_or(false)
        {
            lines.push(text);
        }
    }
    if lines.is_empty() { None } else { Some(lines.join("\n")) }
}

/// " On record: #N ..." for an error message, when a wall already matches.
fn matching_walls_hint(store: &Store, text: &str) -> String {
    let hits = walls_for_hint(store, text, Some(2));
    if hits.is_empty() {
        return String::new();
    }
    let ids: Vec<String> = hits.iter().take(3).map(|w| format!("#{}", w.id)).collect();
    format!(" Walls that may already cover it: {} (get_walls(id=N)).", ids.join(", "))
}

/// What a limit dispute gets instead of the generic reminder.
fn limit_audit(store: &Store, id: i64, prompt: &str) -> String {
    let mut s = format!(
        "[cortex] That disputes a limit (challenge #{id}). Neither agree nor hold from memory: \
         challenged models flip about half their answers either way. Run the wall audit:\n\
         1. State the limit as a measurable claim: what, on what, at what budget.\n\
         2. Whose limit is it: physics, hardware, platform, library default, library version, \
         our design, existing implementations, authority, or budget? The last six are work \
         items with a cost, not walls.\n\
         3. Bound it for this use (ops, bytes, ms on the target), not by the cost of a \
         general implementation.\n\
         4. Date every source, and look up the latest version now, not from memory.\n\
         5. Say what the material you were given already says about it.\n\
         6. Name the cheapest decisive test; if it takes under ~30 minutes, run it.\n\
         7. Change the verdict only with a new fact. Record it with record_wall or \
         update_wall, then resolve_challenge(id={id}, ..., wall_id=N).\n"
    );
    let hits = walls_for_hint(store, prompt, Some(2));
    if !hits.is_empty() {
        s.push_str("On record:\n");
        for w in hits.iter().take(2) {
            s.push_str("  ");
            s.push_str(&crate::walls::render_line(w));
            s.push('\n');
        }
    }
    let rate = crate::walls::base_rate_line(store);
    if !rate.is_empty() {
        s.push_str(&rate);
        s.push('\n');
    }
    s
}

fn str_arg(args: &Value, key: &str) -> String {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn opt_str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Evidence as objects `{kind, text, source?, date?}`, or strings
/// `kind: text @ source @ date` (one per item, or `;`-separated).
fn evidence_arg(v: Option<&Value>) -> Result<Vec<crate::walls::Evidence>, String> {
    let line = |s: &str| {
        crate::walls::parse_evidence_line(s).ok_or_else(|| {
            format!(
                "evidence {s:?}: write `kind: text @ source @ date` with kind one of {}",
                crate::walls::EVIDENCE_KINDS.join(", ")
            )
        })
    };
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => {
            s.split([';', '\n']).filter(|l| !l.trim().is_empty()).map(line).collect()
        }
        Some(Value::Array(items)) => items
            .iter()
            .map(|it| match it {
                Value::String(s) => line(s),
                Value::Object(_) => serde_json::from_value(it.clone())
                    .map_err(|e| format!("evidence item {it}: {e} (needs kind and text)")),
                other => Err(format!("evidence item {other}: expected an object or a string")),
            })
            .collect(),
        Some(other) => Err(format!("`evidence` must be a list, got {other}")),
    }
}

fn topic_arg(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        Some(Value::Array(a)) => Some(a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()),
        Some(Value::String(s)) => Some(vec![s.clone()]),
        _ => None,
    }
}

fn tool_get_walls(args: &Value, store: &Store) -> Result<String, String> {
    if let Some(id) = args.get("id").and_then(|v| v.as_i64()) {
        return match crate::walls::get(store, id).map_err(|e| e.to_string())? {
            Some(w) => Ok(crate::walls::render_full(&w)),
            None => Err(format!("no wall #{id}")),
        };
    }
    let hint = require_hint(args, "get_walls")?;
    let all = crate::walls::all(store).map_err(|e| e.to_string())?;
    if all.is_empty() {
        return Ok("No walls recorded yet. When you accept, dispute or test a limit, record it: \
                   record_wall(claim, provenance, evidence, cheapest_test)."
            .into());
    }
    let (moved, held, open) = crate::walls::base_rate(store).map_err(|e| e.to_string())?;
    let mut out = format!(
        "{} walls on record: {open} open, {held} holding, {moved} moved.",
        all.len()
    );
    let rate = crate::walls::base_rate_line(store);
    if !rate.is_empty() {
        out.push(' ');
        out.push_str(&rate);
    }
    out.push('\n');
    if args.get("detail").and_then(|v| v.as_str()) == Some("full") {
        for w in &all {
            out.push_str("  ");
            out.push_str(&crate::walls::render_line(w));
            out.push('\n');
        }
    } else {
        let hits = walls_for_hint(store, &hint, None);
        if hits.is_empty() {
            out.push_str(&format!("No wall matches `{hint}`."));
            let open_walls: Vec<&crate::walls::Wall> =
                all.iter().filter(|w| w.status == "open").take(5).collect();
            if !open_walls.is_empty() {
                out.push_str(" Open walls, each a test waiting to be run:\n");
                for w in open_walls {
                    out.push_str("  ");
                    out.push_str(&crate::walls::render_line(w));
                    out.push('\n');
                }
            } else {
                out.push('\n');
            }
        } else {
            for w in hits.iter().take(8) {
                out.push_str("  ");
                out.push_str(&crate::walls::render_line(w));
                out.push('\n');
            }
            if hits.len() > 8 {
                out.push_str(&format!("  (+{} more; narrow the hint)\n", hits.len() - 8));
            }
        }
    }
    out.push_str(
        "Full record: get_walls(id=N). Change one: update_wall(id, ...). A verdict changes \
         only with a new fact: a measurement, or a dated source.",
    );
    Ok(out)
}

fn tool_record_wall(args: &Value, store: &Store) -> Result<String, String> {
    let new = crate::walls::NewWall {
        claim: str_arg(args, "claim"),
        provenance: str_arg(args, "provenance"),
        evidence: evidence_arg(args.get("evidence"))?,
        status: opt_str_arg(args, "status"),
        topic: topic_arg(args.get("topic")).unwrap_or_default(),
        untested: str_arg(args, "untested"),
        cheapest_test: str_arg(args, "cheapest_test"),
        revisit_when: str_arg(args, "revisit_when"),
        revisit_after: opt_str_arg(args, "revisit_after"),
        challenge_id: args.get("challenge_id").and_then(|v| v.as_i64()),
        links: str_arg(args, "links"),
    };
    let (wall, notes) = crate::walls::record(store, new).map_err(|e| e.to_string())?;
    let mut out = format!("Recorded wall #{}.\n{}", wall.id, crate::walls::render_full(&wall));
    for n in notes {
        out.push_str(&format!("Note: {n}\n"));
    }
    let rate = crate::walls::base_rate_line(store);
    if !rate.is_empty() {
        out.push_str(&rate);
    }
    Ok(out)
}

fn tool_update_wall(args: &Value, store: &Store) -> Result<String, String> {
    let id = args.get("id").and_then(|v| v.as_i64()).ok_or("missing `id`")?;
    let upd = crate::walls::WallUpdate {
        status: opt_str_arg(args, "status"),
        provenance: opt_str_arg(args, "provenance"),
        evidence: evidence_arg(args.get("evidence"))?,
        topic: topic_arg(args.get("topic")),
        untested: opt_str_arg(args, "untested"),
        cheapest_test: opt_str_arg(args, "cheapest_test"),
        revisit_when: opt_str_arg(args, "revisit_when"),
        revisit_after: opt_str_arg(args, "revisit_after"),
        links: opt_str_arg(args, "links"),
    };
    let before = crate::walls::get(store, id).ok().flatten().map(|w| w.status);
    let (wall, notes) = crate::walls::update(store, id, upd).map_err(|e| e.to_string())?;
    let mut out = format!("Updated wall #{id}.\n{}", crate::walls::render_full(&wall));
    if matches!(wall.status.as_str(), "moved" | "retired") && before.as_deref() != Some(wall.status.as_str()) {
        let n = crate::reconcile::dispute_entries_citing_wall(store, id, &wall.status).unwrap_or(0);
        if n > 0 {
            out.push_str(&format!("{n} knowledge entr(ies) citing wall #{id} are now served as disputed.\n"));
        }
    }
    for n in notes {
        out.push_str(&format!("Note: {n}\n"));
    }
    Ok(out)
}

// ── edit_guard ──────────────────────────────────────────────────────────────

/// Never warn about the same trap twice in one session.
/// Never warn more than this many times in one session, whatever matches.
const EDIT_GUARD_SESSION_CAP: usize = 4;
/// An unsolicited warning has to clear a higher bar than an asked-for one.
const EDIT_GUARD_MIN_SCORE: usize = 3;

/// Surface a known trap AT THE MOMENT OF THE EDIT, not at session boot.
///
/// Retrieval is pull: a trap in the store only helps if the agent thinks to ask,
/// and the moment it is least likely to ask is the moment it is most sure — the
/// recorded anti-pattern "check cortex when most confident" exists because that
/// is when the checking stops. This is the same knowledge, pushed.
///
/// The whole design problem is not finding matches, it is NOT SPEAKING. A hook
/// that fires on every edit is wallpaper within a session: this very project has
/// a hook that printed "No preview server is running" on some fifteen
/// consecutive edits, useful once and ignored thereafter — and an ignored
/// warning is worse than none, because it trains the reader to skip the next.
///
/// So: at most one trap per edit, never the same trap twice in a session, at
/// most four in total, and a match threshold higher than ordinary retrieval
/// uses. Silence is the expected outcome and returns an empty string.
fn tool_edit_guard(args: &Value, store: &Store, session_id: &str, repo_root: &Path) -> Result<String, String> {
    let file_path = args.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
    let mut texts: Vec<String> = Vec::new();
    if let Some(t) = dependency_revisits(store, session_id, file_path, edit_added(args)) {
        texts.push(t);
    }
    if let Some(hit) = edit_guard_match(args, store, session_id, &[])? {
        edit_guard_record(store, session_id, hit.id, &hit.file, hit.text.len());
        texts.push(hit.text);
    }
    if let Some(t) = crate::edit_lint::EditLint::after_edit(store, session_id, repo_root, file_path, edit_added(args)) {
        texts.push(t);
    }
    let indexed = crate::sources::InUse::after_edit(repo_root, file_path);
    if !indexed.is_empty() {
        texts.push(indexed);
    }
    if texts.is_empty() {
        return Ok(String::new());
    }
    Ok(crate::push::deliver(args, &texts.join("\n\n")))
}

/// The text an edit adds: Edit sends new_string (as `added`), Write sends
/// content. Either may be absent.
fn edit_added(args: &Value) -> &str {
    args.get("added")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| args.get("content").and_then(|v| v.as_str()))
        .unwrap_or("")
}

/// A manifest edit that moves a package some wall is bound to: that wall,
/// pushed once per session. Called by every edit hook path.
pub(crate) fn dependency_revisits(
    store: &Store,
    session_id: &str,
    file_path: &str,
    added: &str,
) -> Option<String> {
    let names = crate::walls::changed_dependencies(file_path, added);
    let file = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    wall_revisits(store, session_id, &format!("This edit to {file}"), &names)
}

/// A trap the edit guard would raise for one edit, before anything is recorded.
pub(crate) struct GuardHit {
    pub id: i64,
    pub file: String,
    pub text: String,
}

/// Everything the edit guard decides and nothing it records, so a host that
/// must warn before the edit lands (VS Code, at PreToolUse) can record the
/// warning only once the edit has gone through. `exclude` holds traps already
/// raised elsewhere in the same hook call.
pub(crate) fn edit_guard_match(
    args: &Value,
    store: &Store,
    session_id: &str,
    exclude: &[i64],
) -> Result<Option<GuardHit>, String> {
    let added = edit_added(args);
    // A one-line tweak carries no context to judge; matching it produces noise.
    if added.len() < 120 {
        return Ok(None);
    }

    let file_path = args.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
    if crate::push::is_prose_file(file_path) {
        return Ok(None);
    }
    // One warning per file per session. "Never the same trap twice" is not
    // enough on its own: a file gets edited fifteen times in a row during real
    // work, and a fresh trap on each of those edits is the wallpaper outcome by
    // a slower route. Caught by a test that expected silence and got a warning.
    if store.edit_guard_warned_file(session_id, file_path).unwrap_or(false) {
        return Ok(None);
    }
    let mut already = store.edit_guard_fired_ids(session_id).unwrap_or_default();
    if already.len() >= EDIT_GUARD_SESSION_CAP {
        return Ok(None);
    }
    already.extend_from_slice(exclude);

    // Score the ADDED text against each trap. `wrong` carries the shape to
    // avoid, so it is the part worth matching; the description gives the topic.
    //
    // Overlap alone is not evidence: a large edit shares common words with most
    // of the store, which is how a C# grammar trap was raised on a game's
    // difficulty table. `best_trap` also requires a DISTINCTIVE shared word --
    // one found in at most a few traps.
    let tokens = hint_tokens(added);
    if tokens.is_empty() {
        return Ok(None);
    }
    let aps = store.all_anti_patterns().map_err(|e| e.to_string())?;
    let bar = crate::push::Bar { min_score: EDIT_GUARD_MIN_SCORE, ..crate::push::EDIT_BAR };
    let identifiers = crate::push::identifier_tokens(added);
    let Some(m) = crate::push::best_trap(&aps, &tokens, &identifiers, &already, bar) else {
        return Ok(None);
    };
    let (score, ap) = (m.score, m.ap);
    let Some(id) = ap.id else { return Ok(None) };

    // Short by construction. The point is to interrupt, not to teach; the full
    // entry is one get_anti_patterns call away and the description names it.
    let file = if file_path.is_empty() { "this edit" } else { file_path };
    let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
    let text = format!(
        "[cortex] {file} touches a recorded trap #{id} (matched on: {}; overlap {score}):\n  {}\n  → {}\n  (If it does not apply to this edit, ignore it.)",
        m.distinctive.join(", "),
        crate::push::clip(&ap.description, 300),
        crate::push::clip(&ap.correct, 420),
    );
    Ok(Some(GuardHit { id, file: file_path.to_string(), text }))
}

/// Record a warning as raised and DELIVERED. Delivered only in the form the host
/// shows the model -- the plain-text version of this warning was logged for
/// months and never seen -- and, for a warning given before its edit, only once
/// the edit went through.
pub(crate) fn edit_guard_record(store: &Store, session_id: &str, id: i64, file: &str, chars: usize) {
    let _ = store.record_edit_guard_fire(session_id, id, file);
    let _ = store.record_push(session_id, "edit_guard", &id.to_string(), Some(id), chars);
}

// ── compact_output ──────────────────────────────────────────────────────────
//
// The PostToolUse(Bash) observer. The name is kept because every installed hook
// calls it by name; the job changed. It reads each command's stdout and stderr
// for the build/test verdict (test_signal) and for failures the store already
// knows, and answers the second with `additionalContext` -- the only hook output
// the model sees. It no longer compacts: a hook cannot replace a Bash result,
// so the compacted copies it used to return were written to a debug log and
// never reached the agent (see push.rs).
//
// This tool never executes anything, so it adds no execution surface and cannot
// bypass permissions.
fn tool_compact_output(
    args: &Value,
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    let command = args["command"].as_str().ok_or("missing `command`")?;
    let field = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("");

    // cargo/rustc write diagnostics to STDERR and test results to STDOUT, so we
    // must consider both streams — an stdout-only filter would miss every error.
    // A command that exited non-zero arrives from PostToolUseFailure instead,
    // with its output in `error`; some callers pass one combined `output`.
    let raw: String = ["stdout", "stderr", "error", "output"]
        .iter()
        .map(|k| field(k))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    // A command that printed nothing can still have worked in unindexed code.
    let indexed = crate::sources::InUse::after_command(repo_root, command);
    if raw.is_empty() {
        return Ok(crate::push::deliver(args, &indexed));
    }

    // Score the session's knowledge from this run, if it was a build or test.
    //
    // This is the point where the evidence already arrives: the hook hands over
    // stdout and stderr for every command, and until now the only thing taken
    // from a test run was how many characters it saved. Reading the verdict here
    // costs one substring scan and removes the dependency on anyone remembering
    // to close the session out.
    let verdict = crate::test_signal::classify(command, &raw);
    if let Some(passed) = verdict {
        if !passed {
            // Count it by identity. A single failure is not knowledge; the same
            // failure across sessions is.
            let _ = crate::test_signal::note_failure(store, session_id, command, &raw);
        }
        match crate::test_signal::observe(store, session_id, command, passed) {
            Ok(n) if n > 0 => eprintln!(
                "[cortex] test signal: {} → {} pattern(s) rescored",
                if passed { "pass" } else { "fail" },
                n
            ),
            Err(e) => eprintln!("[cortex] test signal: could not record: {e}"),
            _ => {}
        }
    }

    // NOTHING HERE CAN SHRINK THE OUTPUT THE AGENT READS, and nothing pretends
    // to any more. Claude Code shows the model the Bash result itself; a
    // PostToolUse hook can ADD context but can replace output only for MCP
    // tools (`updatedMCPToolOutput`). This tool used to window and tee every
    // large output and log the difference as "tokens saved": 5,810 compacted
    // copies sat in transcripts as hook attachments the model never received,
    // 4,548 tee files were never read, and the scoreboard reported ~686k tokens
    // a fortnight saved that were not. The observed volume is still logged --
    // as volume, with nothing claimed.
    let observed = raw.chars().count();
    let _ = store.log_compression_saving(session_id, command, observed, observed);

    let mut texts: Vec<String> = Some(indexed).into_iter().filter(|notice| !notice.is_empty()).collect();
    // What the agent CAN be told: that this failure is one the store already
    // knows. Delivered as additionalContext, once per failure per session.
    if verdict == Some(false) {
        if let Some(mut p) = crate::push::failure_recall(store, &raw) {
            if let Some(line) = p
                .anti_pattern_id
                .and_then(|ap| crate::reconcile::recurrence_after_delivery(store, session_id, &p.key, ap))
            {
                p.text.push_str("\n");
                p.text.push_str(&line);
            }
            let under_cap = store
                .push_count(session_id, "failure_recall")
                .map(|n| n < crate::push::FAILURE_PUSH_SESSION_CAP)
                .unwrap_or(false);
            if under_cap
                && store
                    .record_push(session_id, "failure_recall", &p.key, p.anti_pattern_id, p.text.len())
                    .unwrap_or(false)
            {
                texts.push(p.text);
            }
        }
    }
    // And that a package this command just moved carries a limit on record.
    let moved = crate::walls::cargo_reported_changes(&raw);
    if let Some(t) = wall_revisits(store, session_id, "This command", &moved) {
        texts.push(t);
    }
    if texts.is_empty() {
        return Ok(String::new());
    }
    Ok(crate::push::deliver(args, &texts.join("\n\n")))
}

// ── semantic_search ───────────────────────────────────────────────────────────

fn tool_semantic_search(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    sessions: &SessionRegistry,
    session_id: &str,
) -> Result<String, String> {
    let query = args["query"].as_str().ok_or("missing `query`")?;
    let limit = args["limit"].as_u64().unwrap_or(5) as usize;

    let results = hybrid_search(store, query, units, limit);
    let keyword = keyword_search(query, units);

    if results.is_empty() && keyword.is_empty() {
        let _ = store.log_query_gap(
            "semantic_search",
            query,
            Some(session_id),
            Some("no semantic or keyword matches"),
        );
        return Ok(format!("No results for `{query}`."));
    }

    let mut header = format!("Search: `{query}`\n\n");

    // Build (hash, text, refetch) triples for session-aware rendering
    let mut items: Vec<(String, String, String)> = Vec::new();

    if !results.is_empty() {
        header.push_str("## Semantic matches\n");
        for r in &results {
            let entry = format!(
                "### `{}` ({:.0}% match)\n{}\n",
                r.unit.name, r.score * 100.0, r.unit.compressed
            );
            let hash = sha256_hex(entry.as_bytes());
            items.push((hash, entry, refetch_unit(r.unit)));
        }
    }

    // Keyword-only extras not already in semantic results
    let semantic_ids: Vec<&str> = results.iter().map(|r| r.unit.id.as_str()).collect();
    let extras: Vec<_> = keyword.iter()
        .filter(|u| !semantic_ids.contains(&u.id.as_str()))
        .take(3)
        .collect();

    let mut out = header;
    out.push_str(&render_with_session(&items, sessions, session_id));

    if !extras.is_empty() {
        out.push_str("## Keyword matches\n");
        for u in extras {
            out.push_str(&format!("- `{}` ({}): {}\n", u.name, u.kind, u.summary));
        }
    }

    Ok(out)
}

// ── get_item ──────────────────────────────────────────────────────────────────

fn tool_get_item(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    sessions: &SessionRegistry,
    session_id: &str,
) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("missing `name`")?;
    let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("").trim();

    let candidates = resolve_candidates(name, scope, units);

    let unit = candidates.first().copied().ok_or_else(|| {
        let detail = if scope.is_empty() {
            "no indexed item with exact name".to_string()
        } else {
            format!("no indexed item named `{name}` in scope `{scope}`")
        };
        let _ = store.log_query_gap("get_item", name, Some(session_id), Some(&detail));
        if scope.is_empty() {
            format!("no item named `{name}`")
        } else {
            format!("no item named `{name}` in scope `{scope}`")
        }
    })?;

    let mut header = format!("# `{}` ({})\n\nmodule: `{}`\n\n",
        unit.name, unit.kind, unit.module_path);

    // The index spans several projects and two engine forks, so one bare name can
    // match units with wildly different surfaces — `Canvas` resolves to four units
    // with 115, 164, 4 and 4 methods. Returning one silently made the answer a
    // coin flip; list the alternatives so the caller can tell which they got.
    if candidates.len() > 1 {
        header.push_str(&format!(
            "> **{} other indexed items share this name.** Showing `{}`. \
             Disambiguate with `scope`, or pass the full id as `name`.\n>\n",
            candidates.len() - 1,
            unit.id,
        ));
        for other in &candidates[1..] {
            header.push_str(&format!(
                "> - `{}` ({}, {} methods)\n",
                other.id,
                other.kind,
                count_methods(&other.compressed),
            ));
        }
        header.push('\n');
    }

    let hash = sha256_hex(unit.compressed.as_bytes());
    // `resend` is how a reference becomes the item again. "Already sent" can
    // mean "no longer visible" once the client compacts its context, and without
    // this flag every get_item for that unit would answer with the same reference.
    let rendered = if args.get("resend").and_then(|v| v.as_bool()).unwrap_or(false) {
        sessions.mark_sent(session_id, &hash);
        format!("{}\n", unit.compressed)
    } else {
        render_with_session(
            &[(hash, unit.compressed.clone(), refetch_unit(unit))],
            sessions,
            session_id,
        )
    };

    Ok(format!("{header}{rendered}"))
}

fn tool_get_syntax(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    session_id: &str,
) -> Result<String, String> {
    let symbol = args["symbol_name"].as_str().ok_or("missing `symbol_name`")?;
    let candidate = find_symbol_unit(symbol, units);

    let Some(unit) = candidate else {
        let suggestions = similar_symbol_units(symbol, units, 5);

        if suggestions.is_empty() {
            let _ = store.log_query_gap(
                "get_syntax",
                symbol,
                Some(session_id),
                Some("no symbol match or similar suggestions"),
            );
            return Err(format!("no symbol found for `{symbol}`"));
        }

        let _ = store.log_query_gap(
            "get_syntax",
            symbol,
            Some(session_id),
            Some("no exact symbol match; only similar suggestions"),
        );

        let names = suggestions
            .iter()
            .map(|u| format!("{} ({})", u.name, u.module_path))
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!("no exact symbol found for `{symbol}`. Similar: {names}"));
    };

    let mut sig = String::new();
    let mut fields = String::new();
    let mut methods = String::new();
    let mut variants = Vec::new();

    for line in unit.compressed.lines() {
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("sig:") {
            sig = v.trim().to_string();
        } else if let Some(v) = trimmed.strip_prefix("fields:") {
            fields = v.trim().to_string();
        } else if let Some(v) = trimmed.strip_prefix("methods:") {
            methods = v.trim().to_string();
        } else if trimmed.starts_with(&format!("{}::", unit.name)) {
            variants.push(trimmed.to_string());
        }
    }

    let mut out = String::new();
    out.push_str(&format!("Symbol: {}\nKind: {}\nModule: {}\n", unit.name, unit.kind, unit.module_path));

    if !sig.is_empty() {
        out.push_str(&format!("\nSignature\n{}\n", sig));
    }
    if !fields.is_empty() {
        out.push_str(&format!("\nFields\n{}\n", fields));
    }
    if !methods.is_empty() {
        out.push_str(&format!("\nMethods\n{}\n", methods));
    }
    if !variants.is_empty() {
        out.push_str("\nVariants\n");
        for v in variants.iter().take(20) {
            out.push_str(&format!("- {}\n", v));
        }
    }

    if sig.is_empty() && fields.is_empty() && methods.is_empty() && variants.is_empty() {
        out.push_str("\nNo structured signature details found. Use get_item for full compressed entry.");
    }

    Ok(out)
}

fn tool_get_usage_examples(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    session_id: &str,
) -> Result<String, String> {
    let symbol = args["symbol_name"].as_str().ok_or("missing `symbol_name`")?;
    let tier = args.get("tier").and_then(|v| v.as_str());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;

    let db_examples = store
        .get_symbol_examples(symbol, tier, limit)
        .map_err(|e| e.to_string())?;

    let mut out = String::new();
    out.push_str(&format!("Usage examples for `{}`\n\n", symbol));

    if !db_examples.is_empty() {
        out.push_str("From symbol_examples\n");
        for (idx, (file, line, snippet, source_tier)) in db_examples.iter().enumerate() {
            out.push_str(&format!(
                "{}. {}{} [{}]\n",
                idx + 1,
                file,
                line.map(|n| format!(":{}", n)).unwrap_or_default(),
                source_tier,
            ));
            let compact = snippet.lines().take(16).collect::<Vec<_>>().join("\n");
            out.push_str(&format!("{}\n\n", compact));
        }
        return Ok(out);
    }

    let fallback = units
        .iter()
        .filter(|u| {
            u.id == symbol
                || u.name == symbol
                || u.id.ends_with(&format!("::{}", symbol))
                || u.name.eq_ignore_ascii_case(symbol)
                || u.compressed.contains(symbol)
        })
        .take(limit)
        .collect::<Vec<_>>();

    if fallback.is_empty() {
        let _ = store.log_query_gap(
            "get_usage_examples",
            symbol,
            Some(session_id),
            Some("no symbol_examples rows and no indexed fallback units"),
        );
        return Err(format!("no usage examples found for `{}`", symbol));
    }

    out.push_str("Fallback from indexed units\n");
    for (idx, unit) in fallback.iter().enumerate() {
        out.push_str(&format!(
            "{}. {} ({})\n",
            idx + 1,
            unit.id,
            unit.module_path
        ));
        let compact = unit.compressed.lines().take(16).collect::<Vec<_>>().join("\n");
        out.push_str(&format!("{}\n\n", compact));
    }

    Ok(out)
}

fn tool_get_helper(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    session_id: &str,
) -> Result<String, String> {
    let symbol = args["symbol_name"].as_str().ok_or("missing `symbol_name`")?;
    let intent = args.get("intent").and_then(|v| v.as_str()).unwrap_or("");
    let intent_lower = intent.to_lowercase();

    let catalog = store
        .get_symbol_catalog_entry(symbol)
        .map_err(|e| e.to_string())?;
    let unit = find_symbol_unit(symbol, units);

    let (resolved_name, kind, module_path, signature, helper_tags) = if let Some(c) = catalog {
        (c.0, c.1, c.2, c.3.unwrap_or_default(), c.5)
    } else if let Some(u) = unit {
        (
            u.id.clone(),
            u.kind.clone(),
            u.module_path.clone(),
            u.summary.clone(),
            u.name.clone(),
        )
    } else {
        let similar = store
            .find_symbol_catalog_similar(symbol, 5)
            .map_err(|e| e.to_string())?;
        if similar.is_empty() {
            let _ = store.log_query_gap(
                "get_helper",
                symbol,
                Some(session_id),
                Some("no catalog entry and no similar symbols"),
            );
            return Err(format!("no helper guidance found for `{}`", symbol));
        }
        let _ = store.log_query_gap(
            "get_helper",
            symbol,
            Some(session_id),
            Some("no exact symbol in catalog; returned similar hints"),
        );
        let hints = similar
            .iter()
            .map(|(n, k, m)| format!("{} ({}, {})", n, k, m))
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!("no exact symbol for `{}`. Similar: {}", symbol, hints));
    };

    let mut guidance: Vec<String> = Vec::new();

    if kind == "enum" {
        guidance.push("Use `get_syntax` first to confirm exact variant names before wiring logic.".to_string());
    }
    if resolved_name.contains("Action") {
        guidance.push("Dispatch through `canvas.run(Action::...)` instead of direct mutation paths.".to_string());
    }
    if resolved_name.contains("Condition") {
        guidance.push("Prefer declarative branching with `Action::Conditional` over ad-hoc if/match in update loops.".to_string());
    }
    if resolved_name.contains("Target") || resolved_name.contains("Location") {
        guidance.push("Use constructor helpers rather than tuple-style enum assumptions for target/location values.".to_string());
    }
    if kind == "fn" || kind == "method" {
        guidance.push("Pull usage snippets with `get_usage_examples` to verify common call shapes.".to_string());
    }

    if intent_lower.contains("refactor") || intent_lower.contains("change") {
        guidance.push("Run `simulate_change` before edits to estimate blast radius and test scope.".to_string());
    }
    if intent_lower.contains("safe") || intent_lower.contains("pitfall") {
        guidance.push("Check `get_anti_patterns` before coding to avoid known regressions.".to_string());
    }
    if intent_lower.contains("example") || intent_lower.contains("usage") {
        guidance.push("Call `get_usage_examples` for concrete, local callsite references.".to_string());
    }

    if !helper_tags.trim().is_empty() {
        guidance.push(format!("Related helper tags: {}", helper_tags));
    }

    if guidance.is_empty() {
        guidance.push("No special helper heuristics matched; use get_syntax + get_usage_examples for the safest path.".to_string());
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Helper guidance for `{}`\nKind: {}\nModule: {}\n",
        resolved_name, kind, module_path
    ));
    if !signature.trim().is_empty() {
        out.push_str(&format!("Signature hint: {}\n", signature));
    }
    out.push_str("\nRecommendations\n");
    for (idx, g) in guidance.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", idx + 1, g));
    }

    Ok(out)
}

// ── get_context ───────────────────────────────────────────────────────────────

fn tool_get_context(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    repo_root: &Path,
    prefs_summary: &str,
    session_id: &str,
) -> Result<String, String> {
    let hint = args["hint"].as_str().ok_or("missing `hint`")?;
    let budget = args["token_budget"].as_u64().unwrap_or(2000) as usize;

    // Augment hint with matching unit summaries for better semantic retrieval
    let augmented = augment_hint(hint, units);

    let delta_opts = crate::git::DeltaOptions {
        include: args.get("delta_include").and_then(|v| v.as_str()).map(str::to_string),
        exclude: args.get("delta_exclude").and_then(|v| v.as_str()).map(str::to_string),
        max_files: args.get("delta_max_files").and_then(|v| v.as_u64()).unwrap_or(8) as usize,
        max_patch_lines: args.get("delta_max_patch_lines").and_then(|v| v.as_u64()).unwrap_or(40) as usize,
    };

    let packet = build_context_packet_with(store, units, &augmented, budget, Some(repo_root), Some(&delta_opts))
        .map_err(|e| e.to_string())?;
    let walls = walls_section(store, hint);

    if packet.relevant_units.is_empty()
        && packet.patterns.is_empty()
        && packet.anti_patterns.is_empty()
        && packet.annotations.is_empty()
        && walls.is_empty()
    {
        let _ = store.log_query_gap(
            "get_context",
            hint,
            None,
            Some("context packet resolved empty across units/patterns/anti-patterns/annotations"),
        );
        return Ok(format!(
            "No context found for `{hint}`. Run `cortex index` if the index is empty."
        ));
    }

    // Targeted-retrieval telemetry: these patterns were surfaced by relevance
    // to the task hint — closeout joins them with the session outcome to keep
    // survival_rate honest.
    for p in &packet.patterns {
        if let Some(id) = p.id {
            let _ = store.log_session_retrieval(session_id, "patterns", id, "get_context");
        }
    }

    let mut out = String::new();
    if !prefs_summary.trim().is_empty() {
        // The boot sequence calls get_preferences immediately before this, so
        // embedding the full notes blob here bills the agent for it twice. Tier
        // it against this call's own hint — every note is still listed.
        out.push_str(&crate::prefs::tier_notes(prefs_summary, Some(hint), false));
        out.push('\n');
    }
    out.push_str(&render_packet(&packet));
    out.push_str(&walls);
    Ok(out)
}

fn tool_get_delta(args: &Value, store: &Store, repo_root: &Path) -> Result<String, String> {
    // What changed in the CODE'S API, from the journal every index run writes -
    // no git needed. This used to be `git diff` alone, and on a workspace that
    // is not a repository every git failure mapped to empty output, so it
    // answered "No git deltas found." on a tree with four days of edits in it.
    let since_arg = args.get("since").and_then(|v| v.as_str()).unwrap_or("session");
    let cap = args.get("max_changes").and_then(|v| v.as_u64()).unwrap_or(60) as usize;
    let is_git = git::is_git_repo(repo_root);

    let mut out = String::new();
    match crate::indexer::parse_since(since_arg) {
        Some(since) => {
            let changes = crate::indexer::net_changes_since(store.conn(), since)
                .map_err(|e| e.to_string())?;
            let label = if since_arg.eq_ignore_ascii_case("session") {
                "this session".to_string()
            } else {
                since.format("%Y-%m-%d %H:%M UTC").to_string()
            };
            if changes.is_empty() {
                out.push_str(&format!("No API changes since {label}.\n"));
            } else {
                out.push_str(&format!("API changes since {label} ({}):\n", changes.len()));
                out.push_str(&crate::indexer::render_changes(&changes, cap));
            }
        }
        None if is_git => {} // a git ref: handled below
        None => {
            return Err(format!(
                "`since` must be `session`, an RFC 3339 time, or a span like `90m`/`2h`/`1d` \
                 (`{since_arg}` is none of those, and {} is not a git repository, so it \
                 cannot be a ref either)",
                repo_root.display()
            ))
        }
    }

    // The evidence behind the answer: how far up the check ladder the refresh
    // that ran before this call had to go. "No API changes" means something
    // only when it says what was actually checked.
    if let Some(check) = crate::indexer::last_check() {
        out.push_str(&format!("({check})\n"));
    }

    if !is_git {
        out.push_str("(not a git repository - file-level diffs unavailable)\n");
        return Ok(out);
    }

    let opts = crate::git::DeltaOptions {
        include: args.get("include").and_then(|v| v.as_str()).map(str::to_string),
        exclude: args.get("exclude").and_then(|v| v.as_str()).map(str::to_string),
        max_files: args.get("max_files").and_then(|v| v.as_u64()).unwrap_or(128) as usize,
        max_patch_lines: args.get("max_patch_lines").and_then(|v| v.as_u64()).unwrap_or(40) as usize,
    };
    let deltas = if crate::indexer::parse_since(since_arg).is_none() {
        git::commit_deltas_with_options(repo_root, since_arg, "HEAD", &opts).map_err(|e| e.to_string())?
    } else {
        git::head_deltas_with_options(repo_root, &opts).map_err(|e| e.to_string())?
    };
    if deltas.is_empty() {
        out.push_str("No uncommitted file changes.\n");
    } else {
        out.push_str("Files:\n");
        for d in deltas {
            let entry = git::compress_delta(&d);
            out.push_str(&format!("{} {} - {}\n", entry.change, entry.path, entry.summary));
        }
    }
    Ok(out)
}

fn tool_query_graph(args: &Value, store: &Store, session_id: &str) -> Result<String, String> {
    let name = args["name"].as_str().ok_or("missing `name`")?;
    let depth = args["depth"].as_u64().unwrap_or(1) as u8;

    let unit = store.get_unit(name).map_err(|e| e.to_string())?;
    let Some(root) = unit else {
        let _ = store.log_query_gap(
            "query_graph",
            name,
            Some(session_id),
            Some("no graph root node found"),
        );
        return Ok(format!("No graph node found for `{}`", name));
    };

    let (edges, nodes) = graph::subgraph(store.conn(), &root.id, depth).map_err(|e| e.to_string())?;
    if edges.is_empty() {
        let _ = store.log_query_gap(
            "query_graph",
            name,
            Some(session_id),
            Some("graph root has no neighbors for requested depth"),
        );
        return Ok(format!("{} ({}): no graph neighbors", root.name, root.id));
    }

    // Build id → name map from returned nodes for human-readable output.
    let node_name: std::collections::HashMap<&str, &str> = nodes.iter()
        .map(|n| (n.id.as_str(), n.name.as_str()))
        .collect();

    let mut out = String::new();
    out.push_str(&format!("{} ({}) -> {} relations:\n", root.name, root.kind, edges.len()));
    for e in &edges {
        let target_name = node_name.get(e.to_id.as_str()).copied().unwrap_or(&e.to_id);
        out.push_str(&format!("  -[{}]-> {} ({})\n", e.relation.as_str(), target_name, e.to_id));
    }
    Ok(out)
}

/// Preference notes, tiered by how well each matches the hint.
///
/// Takes `store` and `session_id` solely to report a MISS. This was the only
/// hint-taking tool that could not: it read a pre-rendered summary string and
/// had no database to speak to. It is also the most-called tool in the store --
/// 284 calls against 24 gap rows total, none of them from here -- so the tool
/// asked most often about what the project prefers was the one incapable of
/// saying "nothing here bears on that".
fn tool_get_preferences(
    args: &Value,
    store: &Store,
    prefs_summary: &str,
    session_id: &str,
) -> Result<String, String> {
    let _hint = require_hint(args, "get_preferences")?;
    if prefs_summary.trim().is_empty() {
        return Ok("No preferences configured.".to_string());
    }
    let hint = args.get("hint").and_then(|v| v.as_str());
    let full = args.get("detail").and_then(|v| v.as_str()) == Some("full");
    let (matched, total) = crate::prefs::note_match_counts(prefs_summary, hint);
    log_expansion_miss(store, "get_preferences", args, session_id, matched, total);
    Ok(crate::prefs::tier_notes(prefs_summary, hint, full))
}

// ── recall ────────────────────────────────────────────────────────────────────

use crate::recall_match::{recall_score, recall_terms};

/// Matches per recall section printed with their full text; every further match
/// still gets one line.
///
/// Replayed over the 74 real recall calls in the live store: uncapped, the
/// median response was 41KB, one in ten passed 120KB and the largest was 220KB,
/// far past the limit the listing tools already enforce. With five in full and
/// the rest listed: median 17KB, p90 31KB, and no match dropped.
const RECALL_FULL_PER_SECTION: usize = 5;

/// Longest code-unit excerpt recall prints before pointing at get_item. Recall
/// is a knowledge lookup, and one unit (`canvas::core::Canvas`) alone is 22KB.
const RECALL_UNIT_CHARS: usize = 4_000;

fn tool_recall(
    args: &Value,
    store: &Store,
    units: &[CodeUnit],
    sessions: &SessionRegistry,
    session_id: &str,
) -> Result<String, String> {
    let topic = args["topic"].as_str().ok_or("missing `topic`")?;
    let topic_lower = topic.to_lowercase();
    let mut recalled_patterns: Vec<i64> = Vec::new();
    let mut recalled_aps: Vec<i64> = Vec::new();
    let terms = recall_terms(topic);

    let mut out = format!("# Recall: `{topic}`\n\n");
    let mut found = false;

    // API units
    let mut unit_items: Vec<(String, String, String)> = Vec::new();
    let mut scored_units: Vec<(usize, &CodeUnit)> = units
        .iter()
        .map(|u| (recall_score(&[&u.name, &u.compressed], &topic_lower, &terms), u))
        .filter(|(s, _)| *s > 0)
        .collect();
    scored_units.sort_by(|a, b| b.0.cmp(&a.0));
    for u in scored_units.into_iter().take(4).map(|(_, u)| u) {
        let text = cap_unit_text(u, RECALL_UNIT_CHARS);
        let hash = sha256_hex(text.as_bytes());
        unit_items.push((hash, text, refetch_unit(u)));
        found = true;
    }

    if !unit_items.is_empty() {
        out.push_str("## API\n");
        out.push_str(&render_with_session(&unit_items, sessions, session_id));
    }

    // Patterns
    let patterns = store.all_patterns().map_err(|e| e.to_string())?;
    let uses_joined: Vec<String> = patterns.iter().map(|p| p.uses.join(" ")).collect();
    let tags_joined: Vec<String> = patterns.iter().map(|p| p.tags.join(" ")).collect();
    let mut scored_patterns: Vec<(usize, &_)> = patterns
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let score = recall_score(
                &[&p.name, &p.intent, &p.body, &uses_joined[i], &tags_joined[i]],
                &topic_lower,
                &terms,
            );
            (score, p)
        })
        .filter(|(s, _)| *s > 0)
        .collect();
    scored_patterns.sort_by(|a, b| b.0.cmp(&a.0));
    let matched_patterns: Vec<_> = scored_patterns.into_iter().map(|(_, p)| p).collect();

    if !matched_patterns.is_empty() {
        found = true;
        out.push_str("## Patterns\n");
        for (rank, p) in matched_patterns.iter().enumerate() {
            if rank < RECALL_FULL_PER_SECTION {
                out.push_str(&format!("### {} — {}\n", p.name, p.intent));
                out.push_str(&p.body);
                out.push('\n');
            } else {
                out.push_str(&format!(
                    "- {} — {} (expand_memory id={})\n",
                    p.name, p.intent, p.id.unwrap_or(-1)
                ));
            }
            // Telemetry is unchanged for the one-line matches: survival scoring
            // must not shift because the response got shorter.
            if let Some(id) = p.id {
                let _ = store.pattern_used(id);
                let _ = store.log_session_retrieval(session_id, "patterns", id, "recall");
                recalled_patterns.push(id);
            }
        }
        push_more_matched(&mut out, matched_patterns.len());
    }

    // Anti-patterns
    let aps = store.all_anti_patterns().map_err(|e| e.to_string())?;
    let ap_tags: Vec<String> = aps.iter().map(|ap| ap.tags.join(" ")).collect();
    let mut scored_aps: Vec<(usize, &_)> = aps
        .iter()
        .enumerate()
        .map(|(i, ap)| {
            let score = recall_score(
                &[&ap.description, &ap.wrong, &ap.correct, &ap_tags[i]],
                &topic_lower,
                &terms,
            );
            (score, ap)
        })
        .filter(|(s, _)| *s > 0)
        .collect();
    scored_aps.sort_by(|a, b| b.0.cmp(&a.0));
    let matched_aps: Vec<_> = scored_aps.into_iter().map(|(_, ap)| ap).collect();

    if !matched_aps.is_empty() {
        found = true;
        out.push_str("## ⚠ Anti-patterns\n");
        for (rank, ap) in matched_aps.iter().enumerate() {
            if rank < RECALL_FULL_PER_SECTION {
                out.push_str(&format!("✗ {}\n  wrong:   {}\n  correct: {}\n\n",
                    ap.description, ap.wrong, ap.correct));
            } else {
                out.push_str(&format!("- ✗ {}\n", ap.description));
            }
            if let Some(id) = ap.id {
                let _ = store.log_session_retrieval(session_id, "anti_patterns", id, "recall");
                recalled_aps.push(id);
            }
        }
        push_more_matched(&mut out, matched_aps.len());
    }

    // Annotations
    let annotations = store.all_annotations().map_err(|e| e.to_string())?;
    let ann_tags: Vec<String> = annotations.iter().map(|a| a.tags.join(" ")).collect();
    let mut scored_ann: Vec<(usize, &_)> = annotations
        .iter()
        .enumerate()
        .map(|(i, a)| (recall_score(&[&a.topic, &a.body, &ann_tags[i]], &topic_lower, &terms), a))
        .filter(|(s, _)| *s > 0)
        .collect();
    scored_ann.sort_by(|a, b| b.0.cmp(&a.0));
    let matched_annotations: Vec<_> = scored_ann.into_iter().map(|(_, a)| a).collect();

    if !matched_annotations.is_empty() {
        found = true;
        out.push_str("## Notes\n");
        for (rank, a) in matched_annotations.iter().enumerate() {
            if rank < RECALL_FULL_PER_SECTION {
                out.push_str(&format!("[{}] {}\n", a.topic, a.body));
            } else {
                out.push_str(&format!("- [{}] {}\n", a.topic, opening_clause(&a.body, 90).0));
            }
            if let Some(id) = a.id {
                let _ = store.log_session_retrieval(session_id, "annotations", id, "recall");
            }
        }
        push_more_matched(&mut out, matched_annotations.len());
    }

    if !found {
        let _ = store.log_query_gap(
            "recall",
            topic,
            Some(session_id),
            Some("no matching api units, patterns, anti-patterns, or annotations"),
        );
        out.push_str("Nothing found. Consider adding an annotation.\n");
    }

    cap_response(&mut out, "Narrow the topic to see the rest.");
    out.push_str(&crate::reconcile::serving_notes(store, "anti_patterns", &recalled_aps));
    out.push_str(&crate::reconcile::serving_notes(store, "patterns", &recalled_patterns));
    Ok(out)
}

/// Say how a section was shortened, when it was.
fn push_more_matched(out: &mut String, matched: usize) {
    if matched > RECALL_FULL_PER_SECTION {
        out.push_str(&format!(
            "({} more matched and are listed on one line each, closest first; \
             narrow the topic to see them in full)\n\n",
            matched - RECALL_FULL_PER_SECTION
        ));
    }
}

/// How to get a code unit back in full once a response has referenced or
/// shortened it.
fn refetch_unit(u: &CodeUnit) -> String {
    format!("`{}`: get_item name=\"{}\" resend=true", u.name, u.id)
}

/// A unit's compressed text, cut at a line boundary past `max` bytes with a
/// pointer to the whole thing.
fn cap_unit_text(u: &CodeUnit, max: usize) -> String {
    if u.compressed.len() <= max {
        return u.compressed.clone();
    }
    let mut end = max;
    while !u.compressed.is_char_boundary(end) {
        end -= 1;
    }
    let end = u.compressed[..end].rfind('\n').unwrap_or(end);
    format!(
        "{}\n… {} more characters: {}\n",
        &u.compressed[..end],
        u.compressed.len() - end,
        refetch_unit(u),
    )
}

// ── list_patterns ─────────────────────────────────────────────────────────────

fn tool_list_patterns(args: &Value, store: &Store, session_id: &str) -> Result<String, String> {
    let _hint = require_hint(args, "list_patterns")?;
    let patterns = store.all_patterns().map_err(|e| e.to_string())?;
    if patterns.is_empty() {
        return Ok("No approved patterns yet.".into());
    }

    let detail = pattern_detail_tier(args);
    let detail_is_summary = detail == "summary";
    let tokens = args.get("hint").and_then(|v| v.as_str()).map(hint_tokens).unwrap_or_default();

    // Rank first, then expand at most MAX_EXPANDED_ENTRIES of them. This call
    // reached 71,633 characters on the live store with a broad hint and was
    // rejected by the transport, so the mandatory pre-code check failed with an
    // error rather than an answer. An unbounded response is not a large
    // response; it is an absent one.
    let threshold = hint_expand_threshold(&tokens);
    let scores: Vec<usize> = patterns
        .iter()
        .map(|p| {
            let hay =
                format!("{} {} {} {}", p.name, p.intent, p.body, p.uses.join(" ")).to_lowercase();
            text_hint_score(&hay, &tokens)
        })
        .collect();
    let mut ranked: Vec<(usize, usize)> = scores
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, s)| *s >= threshold)
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    let over_cap = ranked.len().saturating_sub(MAX_EXPANDED_ENTRIES);
    let chosen: std::collections::HashSet<usize> =
        ranked.into_iter().take(MAX_EXPANDED_ENTRIES).map(|(i, _)| i).collect();

    if detail_is_summary {
        let mut out = ranked_pattern_listing(&patterns, &scores, &chosen, &tokens, store, session_id);
        log_expansion_miss(store, "list_patterns", args, session_id, chosen.len(), patterns.len());
        if over_cap > 0 {
            out.push_str(&format!(
                "({over_cap} further patterns also matched but were not expanded — the \
                 {MAX_EXPANDED_ENTRIES} closest to your hint are shown.)\n"
            ));
        }
        cap_response(&mut out, "Pass a narrower hint, or detail=\"summary\", to see the rest.");
        let mut shown: Vec<i64> = chosen.iter().filter_map(|&i| patterns[i].id).collect();
        shown.sort_unstable();
        out.push_str(&crate::reconcile::serving_notes(store, "patterns", &shown));
        if tokens.is_empty() {
            out.push_str(
                "\nNote: your hint matched no pattern, so nothing was expanded and no usage signal was \
                 recorded. Try naming the type, API or behaviour you are working with rather than the \
                 intent alone.\n",
            );
        }
        return Ok(out);
    }

    let mut out = format!("{} approved pattern(s):\n\n", patterns.len());
    let mut expanded = 0usize;
    let mut compact = 0usize;
    for (idx, p) in patterns.iter().enumerate() {
        // A pattern relevant to the stated task gets its body preview even at
        // the summary tier — the saving should come from the ones you are not
        // about to use, not from the one you are.
        let relevant = chosen.contains(&idx);
        let detail = if relevant && detail == "summary" { expanded += 1; "standard" } else { detail };
        let marker = if p.survival_rate < 0.4 {
            "⚠"
        } else if p.survival_rate < 0.8 {
            "!"
        } else {
            "✓"
        };

        // A pattern sharing no word with the hint gets one line: still listed,
        // survival marker kept, usage figures and the rest of the intent dropped.
        // Replayed over the 23 real hinted summary calls in the live store:
        // median 50.6KB -> 39.7KB. Listing only hint-related patterns would save
        // more, but every entry being listed is this call's contract.
        if detail == "summary" && !tokens.is_empty() && scores[idx] == 0 {
            if let Some(id) = p.id {
                let _ = store.log_session_retrieval(session_id, "patterns", id, "list_patterns");
            }
            out.push_str(&format!("- {marker} {} — {}\n", p.name, opening_clause(&p.intent, 80).0));
            compact += 1;
            continue;
        }

        out.push_str(&format!(
            "## {} {} (used {}x, reverted {}, survival {:.0}%)\nIntent: {}\n",
            marker,
            p.name,
            p.use_count,
            p.reverted_count,
            p.survival_rate * 100.0,
            p.intent
        ));
        // Only for entries the caller is actually being handed: the check is a
        // few indexed lookups, not something to run over a whole listing.
        if relevant {
            if let Some(note) =
                crate::knowledge::drift_note(store.conn(), &[&p.intent, &p.body], &p.uses, p.approved_at)
            {
                out.push_str(&note);
                out.push('\n');
            }
        }
        // Distinguish a TARGETED expansion from bulk browsing.
        //
        // A listing touches every row on every call, so crediting all of them
        // would recreate the vacuous survival signal this telemetry exists to
        // fix. But the hint-matched ones are genuinely targeted — the agent
        // described a task and these came back expanded — and excluding them
        // entirely is why coverage sat at 5%: agents open with
        // `list_patterns(hint=...)` roughly 100x more often than they call
        // `recall`/`get_context`, so the dominant retrieval path produced no
        // signal at all.
        //
        // Crediting still happens at CLOSEOUT, gated on session outcome and
        // capped, never here.
        if let Some(id) = p.id {
            let tool = if relevant { "list_patterns_hint" } else { "list_patterns" };
            let _ = store.log_session_retrieval(session_id, "patterns", id, tool);
        }

        if detail != "summary" {
            if !p.uses.is_empty() {
                out.push_str(&format!("Uses: {}\n", p.uses.join(", ")));
            }
        }

        if detail == "full" {
            out.push_str(&p.body);
            out.push('\n');
        } else if detail == "standard" {
            let preview = p.body.lines().take(4).collect::<Vec<_>>().join("\n");
            if !preview.trim().is_empty() {
                out.push_str(&preview);
                out.push('\n');
            }
        }

        out.push('\n');
    }
    log_expansion_miss(store, "list_patterns", args, session_id, expanded, patterns.len());

    if detail_is_summary {
        out.push_str(&format!(
            "({} shown by name and intent only{} — pass hint=\"<what you are writing>\" \
             or detail=\"standard\" for the body text.)\n",
            patterns.len() - expanded,
            if expanded > 0 { format!(", {expanded} expanded as relevant") } else { String::new() },
        ));
    }
    if compact > 0 {
        out.push_str(&format!(
            "({compact} of them share no word with your hint and are shown on one line, \
             intent cut where it ends in …)\n"
        ));
    }
    if over_cap > 0 {
        out.push_str(&format!(
            "({over_cap} further patterns also matched but were not expanded — the \
             {MAX_EXPANDED_ENTRIES} closest to your hint are shown.)\n"
        ));
    }

    // Last line of defence. The ranking and the cap should already keep this
    // well under the limit, but a `detail=full` call over a store that keeps
    // growing must degrade to a shorter answer rather than to a transport error.
    cap_response(&mut out, "Pass a narrower hint, or detail=\"summary\", to see the rest.");
    let shown: Vec<i64> = chosen.iter().filter_map(|&i| patterns[i].id).collect();
    out.push_str(&crate::reconcile::serving_notes(store, "patterns", &shown));

    // A hint is mandatory now, so it can no longer be absent — but it can still
    // tokenise to nothing (all stop-words, or terms no pattern uses). Say which
    // happened, because "nothing matched your hint" and "you gave no hint" are
    // different problems with different fixes.
    if tokens.is_empty() {
        out.push_str(
            "
Note: your hint matched no pattern, so nothing was expanded and no              usage signal was recorded. Try naming the type, API or behaviour you              are working with rather than the intent alone.
",
        );
    }
    Ok(out)
}

/// The summary-tier pattern listing, ranked and bounded like get_anti_patterns:
/// hint-matched patterns whole, then those related to the hint on one line,
/// then the rest cut short within `LISTING_BUDGET`, then the tail by id. In
/// store order the matched patterns sat wherever their ids fell, and the whole
/// listing was 41KB at the median and growing with every approval.
fn ranked_pattern_listing(
    patterns: &[crate::model::Pattern],
    scores: &[usize],
    chosen: &std::collections::HashSet<usize>,
    tokens: &[String],
    store: &Store,
    session_id: &str,
) -> String {
    let marker = |p: &crate::model::Pattern| {
        if p.survival_rate < 0.4 { "⚠" } else if p.survival_rate < 0.8 { "!" } else { "✓" }
    };
    // Every row is logged, the matched ones as targeted: see list_patterns.
    for (idx, p) in patterns.iter().enumerate() {
        if let Some(id) = p.id {
            let tool = if chosen.contains(&idx) { "list_patterns_hint" } else { "list_patterns" };
            let _ = store.log_session_retrieval(session_id, "patterns", id, tool);
        }
    }
    let docs: Vec<String> = patterns
        .iter()
        .map(|p| format!("{n} {n} {i} {i} {} {} {}", p.body, p.uses.join(" "), p.tags.join(" "), n = p.name.replace(['-', '_'], " "), i = p.intent).to_lowercase())
        .collect();
    let rel = bm25_scores(&docs, tokens);
    let by_rel = |a: &usize, b: &usize| rel[*b].partial_cmp(&rel[*a]).unwrap_or(std::cmp::Ordering::Equal);
    let mut first: Vec<usize> = chosen.iter().copied().collect();
    first.sort_by(|a, b| scores[*b].cmp(&scores[*a]).then_with(|| by_rel(a, b)).then(a.cmp(b)));
    let mut related: Vec<usize> = (0..patterns.len()).filter(|i| !chosen.contains(i) && rel[*i] > 0.0).collect();
    related.sort_by(|a, b| by_rel(a, b).then(a.cmp(b)));
    related.truncate(RELATED_SHOWN);
    let mut taken = chosen.clone();
    taken.extend(related.iter().copied());

    let mut out = format!(
        "{} approved pattern(s). Most likely to matter first: matched to your hint, related to it, \
         then the rest.\n\n",
        patterns.len()
    );
    for &i in &first {
        let p = &patterns[i];
        out.push_str(&format!(
            "## {} {} (used {}x, reverted {}, survival {:.0}%)\nIntent: {}\n",
            marker(p), p.name, p.use_count, p.reverted_count, p.survival_rate * 100.0, p.intent
        ));
        if let Some(note) = crate::knowledge::drift_note(store.conn(), &[&p.intent, &p.body], &p.uses, p.approved_at) {
            out.push_str(&note);
            out.push('\n');
        }
        if !p.uses.is_empty() {
            out.push_str(&format!("Uses: {}\n", p.uses.join(", ")));
        }
        let preview = p.body.lines().take(4).collect::<Vec<_>>().join("\n");
        if !preview.trim().is_empty() {
            out.push_str(&preview);
            out.push('\n');
        }
        out.push('\n');
    }
    if !related.is_empty() {
        out.push_str("Also related to your hint:\n");
        for &i in &related {
            let p = &patterns[i];
            out.push_str(&format!("- {} {} — {}\n", marker(p), p.name, opening_clause(&p.intent, 160).0));
        }
        out.push('\n');
    }
    let mut rest: Vec<usize> = (0..patterns.len()).filter(|i| !taken.contains(i)).collect();
    rest.sort_by(|a, b| patterns[*b].approved_at.cmp(&patterns[*a].approved_at).then(b.cmp(a)));
    let mut overflow = Vec::new();
    if !rest.is_empty() {
        out.push_str("Every other pattern, newest first:\n");
        for &i in &rest {
            let p = &patterns[i];
            let line = format!("- {} {} — {}\n", marker(p), p.name, opening_clause(&p.intent, REST_CLAUSE_CHARS).0);
            if out.len() + line.len() > LISTING_BUDGET {
                overflow.push(i);
            } else {
                out.push_str(&line);
            }
        }
    }
    if !overflow.is_empty() {
        let names: Vec<String> = overflow
            .iter()
            .filter_map(|&i| patterns[i].id.map(|id| format!("#{id} {}", patterns[i].name)))
            .collect();
        out.push_str(&format!(
            "\n{} more — expand_memory(id) shows one whole: {}\n",
            overflow.len(),
            names.join(", ")
        ));
    }
    out.push_str(
        "\n(Matched patterns show their first lines; detail=\"standard\" shows every body preview, \
         detail=\"full\" every body.)\n",
    );
    out
}

// ── get_anti_patterns ─────────────────────────────────────────────────────────

/// Words too common to discriminate between anti-patterns.
/// The most entries any one call will expand to full remedy or body text.
///
/// Chosen against the live store: a well-aimed hint matches a handful, and the
/// calls that blew past the transport limit matched 60+. Twelve is generous for
/// the first and impossible for the second.
const MAX_EXPANDED_ENTRIES: usize = 12;

/// Hard ceiling on a single tool response, below the transport's own limit so
/// the failure is a readable truncation note instead of a rejected call.
const MAX_RESPONSE_CHARS: usize = 48_000;

const HINT_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "when",
    "code", "function", "write", "writing", "add", "adding", "new", "make",
];

/// Tokens from a task hint, lowercased, short and common words removed.
fn hint_tokens(hint: &str) -> Vec<String> {
    let mut v: Vec<String> = hint
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(|w| w.to_lowercase())
        .filter(|w| w.len() >= 4 && !HINT_STOPWORDS.contains(&w.as_str()))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The number of DISTINCT hint tokens a body of text mentions, matched on word
/// boundaries rather than as bare substrings.
///
/// Substring matching over one concatenated haystack is what made expansion
/// useless. `contains("size")` fires on "resize", "sizes" and "size_hint";
/// `contains("roll")` fires on "controlled" and "scrolling". Measured on the
/// live store, the hint "rust sqlite ALTER TABLE migration add column, MCP tool
/// response size budget" expanded 61 of 193 anti-patterns, among them GIF frame
/// compositing, MSAA, and Slint string literals -- roughly 30,000 characters of
/// content that had nothing to do with the task, which is worse than no
/// expansion because it buries the entries that DO apply.
///
/// A short token must match a whole word. A longer one (>= 6 chars) may match a
/// prefix, so "migration" still finds "migrations" and "migrating" without
/// "size" finding "resize".
fn text_hint_score(haystack: &str, tokens: &[String]) -> usize {
    if tokens.is_empty() {
        return 0;
    }
    let words: std::collections::HashSet<&str> = haystack
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    tokens
        .iter()
        .filter(|t| {
            words.contains(t.as_str())
                || (t.len() >= 6 && words.iter().any(|w| w.len() >= t.len() && w.starts_with(t.as_str())))
        })
        .count()
}

/// The opening clause of a one-line entry, for listing it without its detail.
/// Returns the text and whether it was shortened.
///
/// Cut at the first clause break (` — `, ` - `, `; `, `: `, `. `) between 30
/// and `limit` bytes, else at the last space before `limit`. By project
/// convention a description opens with what goes wrong, so the cut keeps the
/// part that lets a reader recognise the entry.
fn opening_clause(s: &str, limit: usize) -> (String, bool) {
    let s = s.trim();
    if s.len() <= limit {
        return (s.to_string(), false);
    }
    let mut boundary = limit;
    while !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let cut = [" — ", " - ", "; ", ": ", ". "]
        .iter()
        .filter_map(|sep| s.find(sep))
        .filter(|i| (30..=boundary).contains(i))
        .min()
        .or_else(|| s[..boundary].rfind(' ').filter(|&i| i > 30))
        .unwrap_or(boundary);
    (format!("{} …", &s[..cut]), true)
}

/// Last line of defence against a response the transport would reject: cut at
/// `MAX_RESPONSE_CHARS` on a char boundary and say what to narrow.
fn cap_response(out: &mut String, advice: &str) {
    if out.len() <= MAX_RESPONSE_CHARS {
        return;
    }
    let mut keep = MAX_RESPONSE_CHARS;
    while !out.is_char_boundary(keep) {
        keep -= 1;
    }
    out.truncate(keep);
    out.push_str(&format!("\n\n[truncated: this response hit the size limit. {advice}]\n"));
}

/// The score at which an entry is worth expanding.
///
/// One incidental word in common is not evidence of relevance; with a hint of
/// any substance, two are. A one- or two-token hint has nothing to spare, so it
/// keeps the old bar.
fn hint_expand_threshold(tokens: &[String]) -> usize {
    if tokens.len() >= 3 { 2 } else { 1 }
}

/// How many distinct hint tokens this anti-pattern mentions.
fn hint_score(ap: &crate::model::AntiPattern, tokens: &[String]) -> usize {
    let hay = format!("{} {} {} {}", ap.description, ap.wrong, ap.correct, ap.tags.join(" "))
        .to_lowercase();
    text_hint_score(&hay, tokens)
}

/// Every anti-pattern, every time — but the remedy text only where it earns
/// its place.
///
/// This is called at the start of every session and before any non-trivial
/// code, and the full dump had grown to ~49,000 chars (~12k tokens) across 122
/// entries, paid up front, growing with every entry added. Measured against the
/// live DB, descriptions alone are 69% smaller.
///
/// The safety property is that NO anti-pattern is ever hidden: all of them are
/// always listed by description, and the project convention is that a
/// description's first sentence states what goes wrong. What `index` withholds
/// is the wrong/correct remedy pair, which matters once a trap actually
/// applies — and anything matching `hint` is expanded in place, so the entries
/// relevant to the task at hand arrive complete without a second call.
/// Record that a hinted call found nothing worth expanding.
///
/// The highest-signal gap the store can collect, and until now the one it threw
/// away. `get_item("Canvas")` missing is a lookup that failed; a hint expanding
/// NOTHING is the agent stating what it is about to write and being told the
/// store has no bearing on it. That is the question the mandatory pre-code check
/// exists to ask, and the answer was going unrecorded.
///
/// Not logged when `detail="full"` was asked for, because that is a deliberate
/// request to see everything rather than a targeted lookup, and a miss against
/// it means nothing. Not logged for an empty store either: nothing matching when
/// there is nothing to match is not a gap in coverage, it is an empty store, and
/// filling the gap log with it would bury the real ones.
fn log_expansion_miss(
    store: &Store,
    tool: &str,
    args: &Value,
    session_id: &str,
    expanded: usize,
    total: usize,
) {
    if expanded > 0 || total == 0 {
        return;
    }
    if args.get("detail").and_then(|v| v.as_str()) == Some("full") {
        return;
    }
    let Some(hint) = args.get("hint").and_then(|v| v.as_str()) else { return };
    let _ = store.log_query_gap(
        tool,
        hint,
        Some(session_id),
        Some(&format!("hint matched none of {total} entries")),
    );
}

fn tool_get_anti_patterns(args: &Value, store: &Store, session_id: &str) -> Result<String, String> {
    let _hint = require_hint(args, "get_anti_patterns")?;
    let aps = store.all_anti_patterns().map_err(|e| e.to_string())?;
    if aps.is_empty() {
        return Ok("No anti-patterns recorded yet.".into());
    }
    let full = args.get("detail").and_then(|v| v.as_str()) == Some("full");
    let tokens = args.get("hint").and_then(|v| v.as_str()).map(hint_tokens).unwrap_or_default();

    // `since`: the `as of` stamp from a previous response. Entries older than it
    // are counted, not printed.
    //
    // Repetition, not expansion, is what makes a second call expensive. The hint
    // already controls how much of each entry is shown; nothing controlled how
    // many times the same unchanged index was re-sent. A session that checks
    // anti-patterns twice paid twice for one body of knowledge.
    let since = args.get("since").and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&chrono::Utc));

    // Which entries earn their remedy text, decided across the WHOLE set before
    // anything is printed rather than one row at a time.
    //
    // Two separate limits, because they fail differently. The threshold keeps
    // incidental word matches out; the cap keeps a hint that legitimately
    // matches half the store from producing a response nobody can read -- and,
    // at 71,633 characters measured on list_patterns, one the transport rejects
    // outright, which turns the mandatory pre-code check into an error.
    let threshold = hint_expand_threshold(&tokens);
    let scores: Vec<usize> = aps.iter().map(|ap| hint_score(ap, &tokens)).collect();
    let mut ranked: Vec<(usize, usize)> = scores
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, s)| *s >= threshold)
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    let over_cap = ranked.len().saturating_sub(MAX_EXPANDED_ENTRIES);
    let chosen: std::collections::HashSet<usize> =
        ranked.into_iter().take(MAX_EXPANDED_ENTRIES).map(|(i, _)| i).collect();

    // Telemetry is recorded for EVERY entry, shown or not. Only targeted
    // retrievals feed pattern-survival scoring, so suppressing the log for
    // omitted entries would quietly starve the very signal the required hint
    // was introduced to produce. Expanded entries are logged under their own
    // name, as list_patterns does: logging every listed entry as one kind made
    // anti-pattern use unmeasurable (75,554 rows for 456 entries by 2026-09-30).
    for (idx, ap) in aps.iter().enumerate() {
        if let Some(id) = ap.id {
            let tool = if chosen.contains(&idx) { "get_anti_patterns_hint" } else { "get_anti_patterns" };
            let _ = store.log_session_retrieval(session_id, "anti_patterns", id, tool);
        }
    }

    let now = chrono::Utc::now();
    let expanded_block = |ap: &crate::model::AntiPattern, relevant: bool| -> String {
        let drift = if relevant {
            crate::knowledge::drift_note(store.conn(), &[&ap.description, &ap.wrong, &ap.correct], &[], ap.added_at)
                .map(|n| format!("{n}\n"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        format!("### {}\n✗ wrong:   {}\n✓ correct: {}\n{}\n", ap.description, ap.wrong, ap.correct, drift)
    };

    let mut body;
    let mut expanded = 0usize;
    if since.is_some() || full {
        // A delta is short by construction and `full` asks for everything, so
        // both keep the plain listing in store order.
        let mut out = String::new();
        let mut listed = 0usize;
        let mut unchanged = 0usize;
        for (idx, ap) in aps.iter().enumerate() {
            let relevant = chosen.contains(&idx);
            // An unchanged entry is omitted only when it is ALSO not hint-relevant:
            // the caller asked about this topic, so the remedy is what they came for
            // even if they have technically seen it before.
            if let Some(cut) = since {
                if ap.added_at <= cut && !(full || relevant) {
                    unchanged += 1;
                    continue;
                }
            }
            if full || relevant {
                out.push_str(&expanded_block(ap, relevant));
                expanded += 1;
            } else {
                out.push_str(&format!("- {}\n", ap.description));
                listed += 1;
            }
        }
        body = match since {
            Some(cut) => format!(
                "{} anti-pattern(s) — DO NOT do these. {} new or relevant since {}; \
                 {} unchanged and omitted.\n\n",
                aps.len(), expanded + listed, cut.to_rfc3339(), unchanged,
            ),
            None => format!("{} anti-pattern(s) — DO NOT do these:\n\n", aps.len()),
        };
        body.push_str(&out);
    } else {
        // Ranked, and bounded. Every trap used to be listed by description in
        // store order, which hid the very entries it existed to show: past
        // ~50KB the host saves the answer to a file and shows a 2KB preview of
        // the OLDEST entries, which happened on 23 of 97 calls in 14 days, and
        // the store grows by 50+ entries a week. Replayed against 112 edit-guard
        // firings, each joined to the hinted call earlier in the SAME transcript:
        // the fired trap was expanded 21% of the time and buried as a one-liner
        // 71%. Ordered as below it reaches the first three sections 71% of the
        // time at a bounded ~30KB; firing history is the strongest single signal
        // (half the fired traps share no word with the hint).
        let fires = recent_guard_fires(store, ACTIVE_FIRE_DAYS);
        let docs: Vec<String> = aps
            .iter()
            .map(|ap| {
                let tags = ap.tags.join(" ");
                format!("{d} {d} {} {} {tags} {tags}", ap.wrong, ap.correct, d = ap.description).to_lowercase()
            })
            .collect();
        let rel_scores = bm25_scores(&docs, &tokens);
        let by_rel = |a: &usize, b: &usize| rel_scores[*b].partial_cmp(&rel_scores[*a]).unwrap_or(std::cmp::Ordering::Equal);

        let mut first: Vec<usize> = chosen.iter().copied().collect();
        first.sort_by(|a, b| scores[*b].cmp(&scores[*a]).then_with(|| by_rel(a, b)).then(a.cmp(b)));
        let fired_count = |i: usize| aps[i].id.and_then(|id| fires.get(&id).copied()).unwrap_or(0);
        let mut active: Vec<usize> = (0..aps.len()).filter(|i| !chosen.contains(i) && fired_count(*i) > 0).collect();
        active.sort_by(|a, b| fired_count(*b).cmp(&fired_count(*a)).then(aps[*b].added_at.cmp(&aps[*a].added_at)));
        active.truncate(ACTIVE_SHOWN);
        let mut taken: std::collections::HashSet<usize> = chosen.clone();
        taken.extend(active.iter().copied());
        let mut related: Vec<usize> = (0..aps.len()).filter(|i| !taken.contains(i) && rel_scores[*i] > 0.0).collect();
        related.sort_by(|a, b| by_rel(a, b).then(a.cmp(b)));
        related.truncate(RELATED_SHOWN);
        taken.extend(related.iter().copied());

        body = format!(
            "{} anti-pattern(s) — DO NOT do these. Most likely to matter first: matched to your hint, \
             fired by the edit guard lately, related to your hint, then the rest.\n\n",
            aps.len()
        );
        for &i in &first {
            body.push_str(&expanded_block(&aps[i], true));
            expanded += 1;
        }
        if !active.is_empty() {
            body.push_str(&format!("Fired by the edit guard in the last {ACTIVE_FIRE_DAYS} days, most often first:\n"));
            for &i in &active {
                body.push_str(&format!("- {} (×{})\n", aps[i].description, fired_count(i)));
            }
            body.push('\n');
        }
        if !related.is_empty() {
            body.push_str("Also related to your hint:\n");
            for &i in &related {
                body.push_str(&format!("- {}\n", aps[i].description));
            }
            body.push('\n');
        }
        // Newest first: in the replay, store order spent the budget on the
        // oldest entries and left 15 of 112 fired traps reachable only by id;
        // newest first left 3.
        let mut rest: Vec<usize> = (0..aps.len()).filter(|i| !taken.contains(i)).collect();
        rest.sort_by(|a, b| aps[*b].added_at.cmp(&aps[*a].added_at).then(b.cmp(a)));
        let mut unlisted = 0usize;
        if !rest.is_empty() {
            body.push_str("Every other trap, newest first, by what goes wrong:\n");
            for &i in &rest {
                let line = format!("- {}\n", opening_clause(&aps[i].description, REST_CLAUSE_CHARS).0);
                if body.len() + line.len() > LISTING_BUDGET {
                    unlisted += 1;
                } else {
                    body.push_str(&line);
                }
            }
        }
        if unlisted > 0 {
            // Counted, not indexed by id under its first tag: replayed over 482
            // hinted calls, that index was 6-10KB of bare ids without a word of
            // what goes wrong, and one expand_memory call in 2.5 months used it.
            body.push_str(&format!(
                "\n{unlisted} more traps are not listed here; detail=\"full\" lists every one.\n"
            ));
        }
        body.push_str(
            "\n(Past the first sections each trap is cut to its opening clause. A hint naming \
             the API or behaviour expands one; detail=\"full\" shows them all.)\n",
        );
    }

    log_expansion_miss(store, "get_anti_patterns", args, session_id, expanded, aps.len());

    if over_cap > 0 {
        body.push_str(&format!(
            "\n({over_cap} further entries also matched but were not expanded — the {MAX_EXPANDED_ENTRIES} \
             closest to your hint are shown. Narrow the hint to reach the rest.)\n"
        ));
    }

    // Entries shown whole that are disputed or never reconciled with a
    // look-alike: one line each, at most three.
    // Sorted: `chosen` is a HashSet, whose order differs per process, so the
    // notes moved between identical calls.
    let mut shown: Vec<i64> = chosen.iter().filter_map(|&i| aps[i].id).collect();
    shown.sort_unstable();
    body.push_str(&crate::reconcile::serving_notes(store, "anti_patterns", &shown));

    // Limits on record for this task, each with its open edge.
    body.push_str(&walls_section(store, &_hint));

    // The stamp for the next call. Passing it back turns a repeat into a delta.
    body.push_str(&format!("\nas of {}\n", now.to_rfc3339()));
    Ok(body)
}

/// Days of edit-guard firings that count as a trap being active.
const ACTIVE_FIRE_DAYS: i64 = 14;
/// Traps listed whole for having fired lately.
const ACTIVE_SHOWN: usize = 25;
/// Entries listed whole for relevance to the hint beyond those expanded.
const RELATED_SHOWN: usize = 30;
/// The rest are cut to this many bytes of their opening clause.
const REST_CLAUSE_CHARS: usize = 70;
/// Characters a ranked listing may reach before the rest of its tail is named
/// by id (patterns) or counted (anti-patterns): well under the ~50KB at which
/// Claude Code stops showing a tool answer inline.
const LISTING_BUDGET: usize = 30_000;

/// Edit-guard firings per anti-pattern over the last `days`.
fn recent_guard_fires(store: &Store, days: i64) -> HashMap<i64, usize> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
    let mut out = HashMap::new();
    let Ok(mut stmt) = store.conn().prepare(
        "SELECT anti_pattern_id, COUNT(*) FROM edit_guard_fires WHERE fired_at >= ?1 GROUP BY anti_pattern_id",
    ) else {
        return out;
    };
    if let Ok(rows) = stmt.query_map(params![cutoff], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
        for (id, n) in rows.flatten() {
            out.insert(id, n as usize);
        }
    }
    out
}

/// BM25 relevance of each (lowercased) document to the hint tokens.
///
/// Graded where `text_hint_score` is a count of distinct words, so it can order
/// the entries that matched one word, or a rare word, among hundreds that
/// matched none. Same word rule: whole words, and a prefix for tokens of six
/// characters or more.
fn bm25_scores(docs: &[String], tokens: &[String]) -> Vec<f64> {
    if tokens.is_empty() || docs.is_empty() {
        return vec![0.0; docs.len()];
    }
    let split: Vec<Vec<&str>> = docs
        .iter()
        .map(|d| d.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).collect())
        .collect();
    let hit = |w: &str, t: &str| w == t || (t.len() >= 6 && w.len() >= t.len() && w.starts_with(t));
    let n = docs.len() as f64;
    let avg = (split.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.0);
    let idf: Vec<f64> = tokens
        .iter()
        .map(|t| {
            let df = split.iter().filter(|d| d.iter().any(|w| hit(w, t))).count() as f64;
            (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
        })
        .collect();
    split
        .iter()
        .map(|d| {
            let len = d.len() as f64;
            tokens
                .iter()
                .zip(&idf)
                .map(|(t, idf)| {
                    let f = d.iter().filter(|w| hit(w, t)).count() as f64;
                    if f == 0.0 { 0.0 } else { idf * f * 2.2 / (f + 1.2 * (0.25 + 0.75 * len / avg)) }
                })
                .sum()
        })
        .collect()
}

// ── suggest_pattern ───────────────────────────────────────────────────────────

fn tool_suggest_pattern(args: &Value, store: &Store) -> Result<String, String> {
    let name   = args["name"].as_str().ok_or("missing `name`")?;
    let intent = args["intent"].as_str().ok_or("missing `intent`")?;
    let body   = args["body"].as_str().ok_or("missing `body`")?;
    let uses: Vec<String> = args["uses"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    let obs = PendingObservation {
        id: None,
        path: format!("pattern/{}", name.to_lowercase().replace(' ', "_")),
        summary: format!("Copilot suggested pattern: `{}` — {}", name, intent),
        diff_hint: format!("name: {name}\nintent: {intent}\nuses: {}\n\n{body}",
            uses.join(", ")),
        observed_at: chrono::Utc::now(),
    };

    let id = store.add_observation(&obs).map_err(|e| e.to_string())?;

    Ok(format!(
        "Pattern suggestion queued (observation id: {}).\n\
         Run `cortex review` then `cortex crystallize {}` to approve.",
        id, id
    ))
}

// ── list_all ──────────────────────────────────────────────────────────────────

fn tool_list_all(args: &Value, units: &[CodeUnit]) -> Result<String, String> {
    let kind_filter = args["kind"].as_str();
    let detail = list_detail_tier(args);

    let filtered: Vec<_> = units.iter()
        .filter(|u| kind_filter.map_or(true, |k| u.kind == k))
        .collect();

    if filtered.is_empty() {
        return Ok(match kind_filter {
            Some(k) => format!("No items of kind `{k}`."),
            None    => "Index is empty. Run `cortex index`.".into(),
        });
    }

    let mut by_kind: std::collections::BTreeMap<&str, Vec<&&CodeUnit>> =
        std::collections::BTreeMap::new();
    for u in &filtered {
        by_kind.entry(u.kind.as_str()).or_default().push(u);
    }

    let mut out = format!("{} item(s):\n\n", filtered.len());
    for (kind, items) in &by_kind {
        out.push_str(&format!("## {} ({})\n", kind, items.len()));
        for u in items {
            match detail {
                "summary" => {
                    out.push_str(&format!("- `{}`\n", u.name));
                }
                "full" => {
                    out.push_str(&format!("- `{}` — {}\n", u.name, u.summary));
                    let preview = u.compressed.lines().take(8).collect::<Vec<_>>().join("\n");
                    if !preview.trim().is_empty() {
                        out.push_str(&format!("{}\n", preview));
                    }
                }
                _ => {
                    out.push_str(&format!("- `{}` — {}\n", u.name, u.summary));
                }
            }
        }
        out.push('\n');
    }

    Ok(out)
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn list_detail_tier(args: &Value) -> &str {
    match args.get("detail").and_then(|v| v.as_str()) {
        Some("summary") => "summary",
        Some("full") => "full",
        _ => "standard",
    }
}

/// Same tiers as `list_detail_tier`, but defaulting to `summary`.
///
/// `list_patterns` used to default to `standard`, which appends a four-line
/// body preview to every one of the 146 approved patterns — ~88,000 chars
/// (~22k tokens) measured against the live DB, paid at every session boot and
/// growing with the library. `summary` still names every pattern with its
/// intent and survival rate, which is what you need to decide whether one
/// applies; the body arrives via `detail` or a `hint` match.
///
/// Deliberately separate from `list_detail_tier`: that one is also used by
/// `list_all` for code-unit listings, where the caller has asked for a listing
/// and a quieter default would be a regression rather than a saving.
fn pattern_detail_tier(args: &Value) -> &str {
    match args.get("detail").and_then(|v| v.as_str()) {
        Some("standard") => "standard",
        Some("full") => "full",
        _ => "summary",
    }
}

/// Require a task description before answering a knowledge query.
///
/// This is a MECHANISM, not a reminder, because reminders measurably do not
/// work here. Measured across 823 real calls on this workspace:
///
///   get_context / semantic_search / recall  (parameter REQUIRED) -> 100%
///   get_preferences / get_anti_patterns / list_patterns (optional) -> 2-5%
///
/// The instruction "always pass a hint" appeared twice in the project's own
/// operating manual for months and produced 3% compliance on `list_patterns`.
/// Compliance tracked the SCHEMA perfectly and the documentation not at all.
///
/// The hint is not decoration. It selects which entries get expanded (a hinted
/// call is ~42% the size of `detail="full"` while containing what you actually
/// need), and it is the only thing that marks an entry as *targeted*, which is
/// what feeds survival and credibility scoring. A hintless call returned bulk
/// text and taught the system nothing.
///
/// There is deliberately no escape hatch. An escape hatch is what 3% looks like.
/// To review everything, say so: hint="auditing all patterns", detail="full".
fn require_hint(args: &Value, tool: &str) -> Result<String, String> {
    let hint = args.get("hint").and_then(|v| v.as_str()).unwrap_or("").trim();
    if hint.len() >= 3 {
        return Ok(hint.to_string());
    }
    Err(format!(
        "`{tool}` needs a `hint` describing what you are about to do.\n\n\
         It selects which entries are expanded, and marks them as actually \
         retrieved so pattern health is measured on real usage.\n\n\
         Retry as: {tool}(hint: \"<what you are about to write or decide>\")\n\
         Reviewing everything is fine, just say so: \
         {tool}(hint: \"auditing all entries\", detail: \"full\")"
    ))
}

/// Number of methods recorded on a compressed unit.
fn count_methods(compressed: &str) -> usize {
    compressed
        .lines()
        .filter_map(|l| l.strip_prefix("methods:"))
        .flat_map(|l| l.split('|'))
        .filter(|m| !m.trim().is_empty())
        .count()
}

/// Resolve a name (or full unit id) to every matching unit, best first.
///
/// The index spans multiple projects plus the quartz/synful fork, so hundreds of
/// names are ambiguous. An exact id match is always definitive.
///
/// Otherwise the **primary engine wins**: scoped sources are indexed with their
/// scope prefixed onto the module path (`synful::canvas::core`), so the shallowest
/// module path is the unscoped primary. Ranking on richness alone would hand
/// `Canvas` to the synful fork purely because the fork has 164 methods to quartz's
/// 115 — the opposite of the documented precedence, and of what quartz-ctx does
/// with its origin tags. Depth first, then richness to break ties between two
/// equally shallow projects, then id for determinism.
///
/// `scope` restricts to units whose id begins with `<scope>::`.
fn resolve_candidates<'a>(name: &str, scope: &str, units: &'a [CodeUnit]) -> Vec<&'a CodeUnit> {
    if let Some(exact) = units.iter().find(|u| u.id == name) {
        return vec![exact];
    }

    let mut matches: Vec<&CodeUnit> = units
        .iter()
        .filter(|u| u.name == name)
        .filter(|u| scope.is_empty() || u.id.starts_with(&format!("{scope}::")))
        .collect();

    matches.sort_by(|a, b| {
        a.module_path
            .matches("::")
            .count()
            .cmp(&b.module_path.matches("::").count())
            .then_with(|| count_methods(&b.compressed).cmp(&count_methods(&a.compressed)))
            .then_with(|| a.id.cmp(&b.id))
    });
    matches
}

fn find_symbol_unit<'a>(symbol: &str, units: &'a [CodeUnit]) -> Option<&'a CodeUnit> {
    let exact_id = units.iter().find(|u| u.id == symbol);
    let exact_name = units.iter().find(|u| u.name == symbol);
    exact_id
        .or(exact_name)
        .or_else(|| units.iter().find(|u| u.id.ends_with(&format!("::{symbol}"))))
        .or_else(|| units.iter().find(|u| u.name.eq_ignore_ascii_case(symbol)))
}

fn similar_symbol_units<'a>(symbol: &str, units: &'a [CodeUnit], limit: usize) -> Vec<&'a CodeUnit> {
    let symbol_lower = symbol.to_lowercase();
    let mut suggestions: Vec<&CodeUnit> = units
        .iter()
        .filter(|u| u.name.to_lowercase().contains(&symbol_lower))
        .take(limit)
        .collect();
    suggestions.sort_by(|a, b| a.name.cmp(&b.name));
    suggestions
}

fn augment_hint(hint: &str, units: &[CodeUnit]) -> String {
    let hint_lower = hint.to_lowercase();
    let extras: Vec<String> = units.iter()
        .filter(|u| hint_lower.contains(&u.name.to_lowercase()))
        .map(|u| u.summary.clone())
        .collect();

    if extras.is_empty() {
        hint.to_string()
    } else {
        format!("{} {}", hint, extras.join(" "))
    }
}


// ── simulate_change ────────────────────────────────────────────────────────────

fn tool_explain_dependency_path(
    args: &Value,
    store: &Store,
    session_id: &str,
) -> Result<String, String> {
    let from = args["from"].as_str().ok_or("missing `from`")?;
    let to = args["to"].as_str().ok_or("missing `to`")?;
    let max_depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(4) as usize;

    let from_candidates = resolve_graph_candidates(store.conn(), from, 6).map_err(|e| e.to_string())?;
    let to_candidates = resolve_graph_candidates(store.conn(), to, 6).map_err(|e| e.to_string())?;

    // A miss here names a relationship the graph cannot express yet, which is
    // precisely what the gap pipeline should learn from — these two tools were
    // the only code-intelligence tools not feeding it.
    if from_candidates.is_empty() {
        let _ = store.log_query_gap(
            "explain_dependency_path",
            from,
            Some(session_id),
            Some("no graph node matched the `from` endpoint"),
        );
        return Err(format!("no graph node found for `from`: {}", from));
    }
    if to_candidates.is_empty() {
        let _ = store.log_query_gap(
            "explain_dependency_path",
            to,
            Some(session_id),
            Some("no graph node matched the `to` endpoint"),
        );
        return Err(format!("no graph node found for `to`: {}", to));
    }

    let target_ids: HashSet<String> = to_candidates.iter().map(|(id, _, _)| id.clone()).collect();

    let mut found: Option<(String, Vec<(String, String, String)>)> = None;
    let mut chosen_start: Option<(String, String, String)> = None;
    for start in &from_candidates {
        if let Some(path) = bfs_dependency_path(store.conn(), &start.0, &target_ids, max_depth)? {
            chosen_start = Some(start.clone());
            found = Some(path);
            break;
        }
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Dependency path query: from `{}` to `{}` (depth <= {})\n\n",
        from, to, max_depth
    ));

    if from_candidates.len() > 1 {
        let labels = from_candidates
            .iter()
            .map(|(id, name, module)| format!("{} [{} | {}]", id, name, module))
            .collect::<Vec<_>>()
            .join(" | ");
        out.push_str(&format!("From candidates: {}\n", labels));
    }
    if to_candidates.len() > 1 {
        let labels = to_candidates
            .iter()
            .map(|(id, name, module)| format!("{} [{} | {}]", id, name, module))
            .collect::<Vec<_>>()
            .join(" | ");
        out.push_str(&format!("To candidates: {}\n", labels));
    }

    let Some((target_id, path_steps)) = found else {
        out.push_str("No dependency path found within depth limit.");
        return Ok(out);
    };

    if let Some((start_id, start_name, _)) = chosen_start {
        out.push_str(&format!("\nResolved start: {} ({})\n", start_id, start_name));
    }
    if let Some((_, target_name, _)) = to_candidates.iter().find(|(id, _, _)| *id == target_id) {
        out.push_str(&format!("Resolved target: {} ({})\n", target_id, target_name));
    } else {
        out.push_str(&format!("Resolved target: {}\n", target_id));
    }

    out.push_str("\nPath\n");
    for (idx, (from_id, relation, to_id)) in path_steps.iter().enumerate() {
        out.push_str(&format!("{}. {} -[{}]-> {}\n", idx + 1, from_id, relation, to_id));
    }

    Ok(out)
}

fn tool_simulate_change(
    args: &Value,
    store: &Store,
    session_id: &str,
) -> Result<String, String> {
    let item_name = args["item"].as_str().ok_or("missing `item`")?;
    let change_description = args["change"].as_str().unwrap_or("unspecified change");
    let depth = args["depth"].as_u64().unwrap_or(1) as u8;
    let relation_filter = parse_relation_filter(args.get("relation_filter"));

    let mut result = if depth > 1 {
        crate::reasoner::simulator::simulate_change_deep(
            store.conn(),
            item_name,
            change_description,
            depth,
        )
    } else {
        crate::reasoner::simulator::simulate_change(
            store.conn(),
            item_name,
            change_description,
        )
    }.map_err(|e| {
        let _ = store.log_query_gap(
            "simulate_change",
            item_name,
            Some(session_id),
            Some("simulation could not resolve the item in the graph"),
        );
        format!("Simulation failed: {}", e)
    })?;

    if let Some(filter) = relation_filter {
        result
            .affected
            .retain(|a| filter.contains(&a.relation.to_lowercase()));
        result
            .depends_on
            .retain(|a| filter.contains(&a.relation.to_lowercase()));
        result.risk_level = classify_risk(result.affected.len(), result.depends_on.len());

        if result.affected.is_empty() && result.depends_on.is_empty() {
            result.warnings.push(
                "relation_filter removed all matches; broaden filter or omit it for full impact".to_string(),
            );
        }
    }

    Ok(result.render())
}

fn parse_relation_filter(v: Option<&Value>) -> Option<HashSet<String>> {
    let mut set = HashSet::new();
    match v {
        Some(Value::String(s)) => {
            let normalized = s.trim().to_lowercase();
            if !normalized.is_empty() {
                set.insert(normalized);
            }
        }
        Some(Value::Array(items)) => {
            for it in items {
                if let Some(s) = it.as_str() {
                    let normalized = s.trim().to_lowercase();
                    if !normalized.is_empty() {
                        set.insert(normalized);
                    }
                }
            }
        }
        _ => {}
    }

    if set.is_empty() { None } else { Some(set) }
}

fn classify_risk(affected_len: usize, depends_len: usize) -> crate::reasoner::simulator::RiskLevel {
    let basis = affected_len + (depends_len / 2);
    match basis {
        0..=2 => crate::reasoner::simulator::RiskLevel::Low,
        3..=7 => crate::reasoner::simulator::RiskLevel::Medium,
        _ => crate::reasoner::simulator::RiskLevel::High,
    }
}

fn resolve_graph_candidates(
    conn: &Connection,
    name_or_id: &str,
    limit: usize,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(row) = conn
        .query_row(
            "SELECT id, name, module_path FROM graph_nodes WHERE id = ?1 LIMIT 1",
            [name_or_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    {
        seen.insert(row.0.clone());
        out.push(row);
    }

    if out.len() >= limit {
        return Ok(out);
    }

    let mut stmt = conn.prepare(
        "SELECT id, name, module_path FROM graph_nodes
         WHERE name = ?1 OR lower(name) = lower(?1)
         ORDER BY module_path
         LIMIT ?2"
    )?;
    let exact_rows = stmt.query_map(params![name_or_id, limit as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for r in exact_rows {
        let tup = r?;
        if seen.insert(tup.0.clone()) {
            out.push(tup);
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }

    let like = format!("%{}%", name_or_id);
    let mut stmt = conn.prepare(
        "SELECT id, name, module_path FROM graph_nodes
         WHERE id LIKE ?1 OR name LIKE ?1
         ORDER BY module_path
         LIMIT ?2"
    )?;
    let fuzzy_rows = stmt.query_map(params![like, limit as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for r in fuzzy_rows {
        let tup = r?;
        if seen.insert(tup.0.clone()) {
            out.push(tup);
            if out.len() >= limit {
                break;
            }
        }
    }

    Ok(out)
}

fn bfs_dependency_path(
    conn: &Connection,
    start_id: &str,
    target_ids: &HashSet<String>,
    max_depth: usize,
) -> Result<Option<(String, Vec<(String, String, String)>)>, String> {
    if target_ids.contains(start_id) {
        return Ok(Some((start_id.to_string(), Vec::new())));
    }

    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut parent: HashMap<String, (String, String)> = HashMap::new();

    queue.push_back((start_id.to_string(), 0));
    visited.insert(start_id.to_string());

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }

        let neighbors = crate::graph::neighbors(conn, &current).map_err(|e| e.to_string())?;

        for (edge, node) in neighbors {
            if !visited.insert(node.id.clone()) {
                continue;
            }

            parent.insert(
                node.id.clone(),
                (current.clone(), edge.relation.as_str().to_string()),
            );

            if target_ids.contains(&node.id) {
                let mut steps_rev: Vec<(String, String, String)> = Vec::new();
                let mut cursor = node.id.clone();
                while cursor != start_id {
                    if let Some((p, rel)) = parent.get(&cursor).cloned() {
                        steps_rev.push((p.clone(), rel, cursor.clone()));
                        cursor = p;
                    } else {
                        break;
                    }
                }
                steps_rev.reverse();
                return Ok(Some((node.id, steps_rev)));
            }

            queue.push_back((node.id.clone(), depth + 1));
        }
    }

    Ok(None)
}

// ── Phase 0B: protocol session tools ─────────────────────────────────────────

/// begin_protocol_session — activate PROTOCOL mode and return session health.
fn tool_begin_protocol_session(
    args: &Value,
    store: &Store,
    session_id: &str,
) -> Result<String, String> {
    let task = args.get("task").and_then(|v| v.as_str()).unwrap_or("unspecified task");

    // Activate PROTOCOL mode for this session.
    crate::protocol::activate_protocol_mode(store.conn(), session_id)
        .map_err(|e| e.to_string())?;

    let gaps = crate::protocol::top_query_gaps(store.conn(), 3)
        .unwrap_or_default();
    let health = crate::protocol::pattern_health_summary(store.conn())
        .unwrap_or_default();
    let markers = crate::protocol::session_marker_counts(store.conn(), session_id)
        .unwrap_or((0, 0, 0));
    let pending_obs = store.all_observations()
        .map(|v| v.len())
        .unwrap_or(0);
    let pending_proposals = crate::protocol::pending_proposal_count(store.conn())
        .unwrap_or(0);

    let mut report = crate::protocol::status_report(
        store.conn(),
        session_id,
        pending_obs,
        Some(markers),
        &gaps,
        &health,
        pending_proposals,
    ).map_err(|e| e.to_string())?;

    report.insert_str(0, &format!(
        "PROTOCOL session started — task: \"{}\"\n\n",
        task.chars().take(120).collect::<String>()
    ));
    report.push_str("\n\nPhase 0 required: call get_delta → get_preferences → get_anti_patterns → get_context\nWork tools are gated until Phase 0 is complete.");

    Ok(report)
}

/// get_session_health — one-call session status report.
/// Everything currently waiting on a HUMAN decision, rendered for the one
/// surface a human reliably sees: the session-health report in the transcript.
///
/// Before this, drafted skills and pending proposals were visible only through
/// `cortex skill-status` and `cortex health-report` — CLI commands you have to
/// already know to run. Work that needs approval sat in `.cortex/proposals/`
/// with nothing anywhere telling anyone it existed, which is indistinguishable
/// from a system that produces nothing.
///
/// Deliberately quiet when the queue is empty: a banner that always prints is a
/// banner nobody reads.
fn review_queue_line(store: &Store) -> String {
    let drafted: Vec<String> = store
        .conn()
        .prepare("SELECT name FROM skill_candidates WHERE status = 'drafted' ORDER BY name")
        .and_then(|mut st| {
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();

    let proposals: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM proposals WHERE status IN ('pending','trial')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // Failures that keep coming back. Three distinct sessions is the bar: it
    // cannot be reached by one bad afternoon of iterating on a single fix, and
    // anything that clears it has survived being fixed twice already.
    let repeats = crate::test_signal::recurring(store, 3).unwrap_or_default();

    // Disagreements nobody settled. Listed for the AGENT more than the human:
    // an open challenge is a correction that was received and dropped, and the
    // agent that dropped it is the one least likely to remember.
    let open = crate::corrections::open_count(store).unwrap_or(0);

    // Stored lessons whose code moved after they were written. Computed from
    // the change journal, so it costs one query while the journal is empty.
    let drifted = crate::knowledge::drifted_entries(store).len();

    // Limits whose revisit date has come: walls expire (a platform gains a
    // feature, a library moves on), and nothing else would reopen them.
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let due = crate::walls::due_for_revisit(store, &today).unwrap_or_default();

    if drafted.is_empty() && proposals == 0 && repeats.is_empty() && open == 0 && drifted == 0
        && due.is_empty()
    {
        return String::new();
    }

    let mut out = String::from("\n\nAWAITING YOUR REVIEW\n");
    if open > 0 {
        out.push_str(&format!(
            "  {open} unsettled challenge(s) — someone disputed a claim and it was \
             never checked\n    settle each by checking, then resolve_challenge(id, verdict, \
             subject, evidence)\n"
        ));
    }
    for (sig, count, sample) in &repeats {
        let first = sample.lines().next().unwrap_or("").trim();
        let quoted = shell_quote(sig);
        // Both ways out named in full. The old hint suggested recording a trap,
        // which never cleared the failure, and offered no way to dismiss one.
        out.push_str(&format!(
            "  recurring failure `{sig}` — hit in {count} sessions\n    {first}\n    \
             a real trap? {}\n    if not: {}\n",
            crate::cache::launcher_command(&format!(
                "anti-pattern add --description \"...\" --wrong \"...\" --correct \"...\" --resolves {quoted}"
            )),
            crate::cache::launcher_command(&format!("recurring-dismiss {quoted}")),
        ));
    }
    if !drafted.is_empty() {
        out.push_str(&format!(
            "  {} skill draft(s): {}\n    approve: {}   reject: {}\n",
            drafted.len(),
            drafted.join(", "),
            crate::cache::launcher_command("skill-approve <name>"),
            crate::cache::launcher_command("skill-reject <name>"),
        ));
    }
    if proposals > 0 {
        out.push_str(&format!(
            "  {proposals} proposal(s) pending\n    review: {}\n",
            crate::cache::launcher_command("review-proposals")
        ));
    }
    if drifted > 0 {
        out.push_str(&format!(
            "  {drifted} pattern/anti-pattern entr(ies) name code that changed after they were \
             written\n    list: {}  (re-verify, then update or supersede)\n",
            crate::cache::launcher_command("knowledge-drift")
        ));
    }
    for w in &due {
        out.push_str(&format!(
            "  wall #{} is due for revisit (after {}): {}\n    re-check it, then \
             update_wall(id={}, ...) with what you found\n",
            w.id,
            w.revisit_after.as_deref().unwrap_or(""),
            clip_chars(&w.claim, 90),
            w.id
        ));
    }
    out
}

/// The review queue plus the workspace's instruction files: a cortex_suite
/// section this cortex wrote and can now update is review work too, and it is
/// the only signal an existing user gets that one ships.
fn review_block(store: &Store, repo_root: &Path) -> String {
    let mut out = review_queue_line(store);
    let items = crate::instructions::review_items(repo_root);
    if !items.is_empty() {
        if out.is_empty() {
            out.push_str("\n\nAWAITING YOUR REVIEW\n");
        }
        out.push_str(&items);
    }
    out
}

/// Quote a value for the shell the launcher runs in. Signatures carry spaces,
/// backticks and `@`, so a hint printed unquoted would not survive a paste.
fn shell_quote(s: &str) -> String {
    if cfg!(windows) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn tool_get_session_health(
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    let gaps = crate::protocol::top_query_gaps(store.conn(), 3)
        .unwrap_or_default();
    let health = crate::protocol::pattern_health_summary(store.conn())
        .unwrap_or_default();
    let markers = crate::protocol::session_marker_counts(store.conn(), session_id)
        .unwrap_or((0, 0, 0));
    let pending_obs = store.all_observations()
        .map(|v| v.len())
        .unwrap_or(0);
    let pending_proposals = crate::protocol::pending_proposal_count(store.conn())
        .unwrap_or(0);

    let mut report = crate::protocol::status_report(
        store.conn(),
        session_id,
        pending_obs,
        Some(markers),
        &gaps,
        &health,
        pending_proposals,
    ).map_err(|e| e.to_string())?;

    // Self-learning trend line — agents see whether the system is actually
    // improving, every session.
    report.push('\n');
    report.push_str(&crate::scoreboard::compact_line(store));

    // Anything that needs a human decision, on the surface a human actually sees.
    report.push_str(&review_block(store, repo_root));

    // Whatever has quietly stopped working. Silent when everything is live, so
    // this can sit here every session without becoming noise — and when it is
    // not silent, it is naming a mechanism that is doing nothing while looking
    // fine, which is this project's most repeated failure.
    report.push_str(&crate::audit::render_problems(&crate::audit::read_all(store)));
    Ok(report)
}

// ── Phase 0C/0D: knowledge capture tools ─────────────────────────────────────

/// flush_knowledge_markers — stage CORTEX-* tags into the DB.
///
/// Preferred (platform-independent) path: the agent passes `text` containing its own
/// markers. Fallback path: scrape the VS Code Copilot session store. The fallback only
/// works inside VS Code; every other host (Claude Code, Continue, CLI) MUST pass `text`.
fn tool_flush_knowledge_markers(
    args: &Value,
    store: &Store,
    session_id: &str,
    _repo_root: &Path,
) -> Result<String, String> {
    // Priority 1: markers supplied directly by the agent — works on any host.
    let direct_text = args.get("text").and_then(|v| v.as_str()).map(str::trim);

    let all_text = match direct_text.filter(|t| !t.is_empty()) {
        Some(text) => text.to_string(),
        None => {
            // Priority 2: VS Code Copilot session store (VS Code-only).
            let Some(path) = crate::session_store::find_session_store() else {
                return Ok("No `text` provided and VS Code session store not found. \
                    Pass the text containing your CORTEX-* markers as the `text` argument \
                    (required on Claude Code / Continue / CLI). No markers extracted.".to_string());
            };
            let conn = crate::session_store::open_readonly(&path)
                .map_err(|e| e.to_string())?;
            let responses = crate::session_store::recent_assistant_responses(&conn, 60)
                .unwrap_or_default();
            if responses.is_empty() {
                return Ok("No `text` provided and no recent assistant responses in the VS Code session store. No markers extracted.".to_string());
            }
            responses.join("\n\n---\n\n")
        }
    };

    let parsed = crate::markers::parse_markers(&all_text);

    if parsed.is_empty() {
        return Ok("No CORTEX-* markers found. Write markers like [CORTEX-PATTERN: name=\"...\" ...]body[/CORTEX-PATTERN] and pass them as `text` to capture knowledge.".to_string());
    }

    let mut staged = 0usize;
    for marker in &parsed {
        let body = match marker {
            crate::markers::KnowledgeMarker::Pattern { body, .. } => body.clone(),
            crate::markers::KnowledgeMarker::AntiPattern { description, wrong, correct, .. } =>
                format!("{description}\nwrong: {wrong}\ncorrect: {correct}"),
            crate::markers::KnowledgeMarker::Correction { attempted, reason, fix, .. } =>
                format!("attempted: {attempted}\nreason: {reason}\nfix: {fix}"),
            crate::markers::KnowledgeMarker::Adr { context, decision, .. } =>
                format!("Context: {context}\nDecision: {decision}"),
            crate::markers::KnowledgeMarker::PrefsNote { body, .. } => body.clone(),
            crate::markers::KnowledgeMarker::SkillCandidate { summary, .. } => summary.clone(),
            crate::markers::KnowledgeMarker::Wall(w) => crate::walls::marker_body(w),
        };
        let name = marker.display_name();
        let tags_json = "[]".to_string();
        let trust = if let crate::markers::KnowledgeMarker::Pattern { trust, .. } = marker {
            trust.clone()
        } else { "annotated".to_string() };

        let _ = store.conn().execute(
            "INSERT INTO knowledge_markers
                 (session_key, marker_type, name, body, tags, trust_level, raw_tag, promoted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', 0)",
            rusqlite::params![session_id, marker.marker_type(), name, body, tags_json, trust],
        );
        staged += 1;
    }

    let _ = store.conn().execute(
        "UPDATE protocol_sessions SET knowledge_markers_flushed = 1 WHERE session_key = ?1",
        rusqlite::params![session_id],
    );

    let mut out = format!("Extracted {} marker(s) from recent responses:\n", staged);
    for m in &parsed {
        out.push_str(&format!("  [{}] {}\n", m.marker_type(), m.display_name()));
    }
    out.push_str("\nMarkers staged (not yet committed). Call closeout_session(inline_approve=true) with KNOWLEDGE COMMITTED to commit them.");
    Ok(out)
}

/// closeout_session — the single-call session closeout replacing the 7-step checklist.
fn tool_closeout_session(
    args: &Value,
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    let outcome_type = args["outcome_type"].as_str().ok_or("missing `outcome_type`")?;
    if outcome_type == "build_pass" {
        let open = crate::edit_lint::OpenErrors::find(store, session_id, repo_root);
        if !open.is_empty() {
            return Err(crate::edit_lint::OpenErrors::refusal(&open));
        }
    }
    let inline_approve = args.get("inline_approve")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let error_text   = args.get("error_text").and_then(|v| v.as_str());
    let diff_symbols = args.get("diff_symbols").and_then(|v| v.as_str());
    // Platform-independent capture: the agent passes the text containing its own
    // CORTEX-* markers. Falls back to host chat-store scraping when absent.
    let markers_text = args.get("markers_text").and_then(|v| v.as_str());

    // Determine prefs path from repo_root.
    let prefs_path = repo_root.join(".cortex").join("prefs.toml");
    let prefs_path_opt = if prefs_path.exists() { Some(prefs_path.as_path()) } else { None };

    let result = crate::closeout::run_closeout(
        store,
        session_id,
        outcome_type,
        error_text,
        diff_symbols,
        inline_approve,
        repo_root,
        prefs_path_opt,
        markers_text,
    ).map_err(|e| e.to_string())?;

    // Build response.
    let mut out = String::new();

    if inline_approve || result.auto_committed {
        out.push_str(if inline_approve {
            "✓ KNOWLEDGE COMMITTED — session closed.\n\n"
        } else {
            "✓ Session closed. Knowledge committed automatically; a sample is audited \
             (`cortex knowledge audit`), and any entry can be taken back \
             (`cortex knowledge undo ap:<id>`).\n\n"
        });
        out.push_str("Committed to Cortex DB:\n");
        out.push_str(&format!("  {} patterns\n", result.patterns_committed));
        out.push_str(&format!("  {} anti-patterns\n", result.anti_patterns_committed));
        out.push_str(&format!("  {} corrections\n", result.corrections_committed));
        out.push_str(&format!("  {} ADRs\n", result.adrs_committed));
        out.push_str(&format!("  {} prefs notes\n", result.prefs_notes_committed));
        out.push_str(&format!("  {} walls\n", result.walls_committed));
        if result.markers_known > 0 {
            out.push_str(&format!("  ({} marker(s) were already in the store)\n", result.markers_known));
        }
        if result.skill_candidates_staged > 0 {
            out.push_str(&format!("  {} skill candidates staged for Tier 2 consolidation\n",
                result.skill_candidates_staged));
        }
    } else {
        out.push_str("Session closed (staged mode).\n\n");
        if result.markers_staged > 0 {
            out.push_str(&format!("{} markers staged (not committed).\n", result.markers_staged));
            out.push_str("To commit, call closeout_session again with inline_approve=true after user types KNOWLEDGE COMMITTED.\n");
        } else {
            out.push_str("No markers found in recent responses. Write CORTEX-* markers to capture knowledge next session.\n");
        }
    }

    out.push_str(&format!("\nOutcome logged: {} ({})\n", outcome_type,
        if result.outcome_logged { "✓" } else { "failed" }));
    if result.patterns_scored > 0 {
        out.push_str(&format!(
            "Survival telemetry: {} pattern(s) scored from this session's retrievals × outcome\n",
            result.patterns_scored));
    }

    if result.graph_snapshot_written {
        out.push_str("Graph snapshot: ✓ written\n");
    } else {
        // Absence used to be silent, so a snapshot that never happened looked
        // identical to one that did. Say so.
        out.push_str("Graph snapshot: — not written\n");
    }
    // Anything the closeout skipped or repaired, in words. A skipped step that
    // reports nothing is indistinguishable from a step that ran.
    for note in &result.notes {
        out.push_str(&format!("  note: {note}\n"));
    }
    if result.session_snapshot_written {
        out.push_str("Session snapshot: ✓ written to .cortex/mined-tasks/\n");
    }
    if result.mirror_written {
        out.push_str("Mirror: ✓ written to .agent-memory/mirrors/repo/\n");
    }

    // ── Skill-authoring opportunity ───────────────────────────────────────────
    // Surface undrafted candidates NOW, while the agent still has the session
    // in context — it is the only party that can write a skill worth loading.
    let min_occ = crate::prefs::load(&prefs_path)
        .map(|p| p.consolidation.skill_candidate_min_occurrences as i64)
        .unwrap_or(3);
    let candidates: Vec<(String, i64, f64)> = store.conn().prepare(
        "SELECT name, occurrence_count, confidence FROM skill_candidates
         WHERE status = 'candidate' AND draft_path IS NULL AND occurrence_count >= ?1
         ORDER BY occurrence_count DESC LIMIT 2")
        .and_then(|mut stmt| {
            let rows = stmt.query_map(rusqlite::params![min_occ], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();

    for (name, occ, conf) in &candidates {
        out.push_str(&format!(
            "\n⚡ SKILL-AUTHORING OPPORTUNITY: '{}' recurred across {} sessions ({:.0}% pass). \
             You are the author — call propose_skill(name=\"{}\", trigger=..., procedure=<the real \
             step-by-step workflow from your experience, with exact tool calls and pitfalls>). \
             Your text is preserved verbatim.\n",
            name, occ, conf * 100.0, name));
    }

    // Run the consolidation pipeline if it has gone stale.
    //
    // Everything downstream of this — skill detection, gap proposals, survival
    // analysis, trial promotion, drift, meta-analysis — only ever ran when a
    // human happened to type `cortex.ps1 consolidate-pipeline`. A learning loop
    // whose only trigger is someone remembering to pull it is not a loop.
    // Closeout is the natural point: the session that just produced the evidence
    // is the session that should fold it in. Measured at ~4s on a 109-session DB.
    //
    // Failure here must never fail a closeout — the knowledge is already
    // committed by this point, so a broken pipeline gets reported, not raised.
    out.push_str(&run_pipeline_if_stale(store, repo_root));

    // Whatever now needs a human decision, named with the command that does it.
    out.push_str(&review_block(store, repo_root));

    Ok(out)
}

/// Fold this session into the learning loop, if the loop has gone stale.
///
/// Returns a line for the closeout report — empty when the pipeline was fresh,
/// so a closeout that changes nothing says nothing.
fn run_pipeline_if_stale(store: &Store, repo_root: &Path) -> String {
    const STALENESS_HOURS: u32 = 8;

    if !crate::consolidator2::is_stale(store, STALENESS_HOURS) {
        return String::new();
    }

    let prefs_path = repo_root.join(".cortex").join("prefs.toml");
    let prefs = match crate::prefs::load(&prefs_path) {
        Ok(p) => p,
        Err(e) => return format!("\n[consolidation skipped: cannot load prefs — {e}]\n"),
    };

    match crate::consolidator2::run(store, repo_root, &prefs) {
        Ok(r) => format!(
            "\nConsolidation pipeline ran (>{STALENESS_HOURS}h stale): \
             {} clusters, {} skill candidates ({} drafts), {} gap proposals, \
             {} trial promotions, {} meta proposals.\n",
            r.clusters_found, r.skill_candidates_new, r.skill_drafts_written,
            r.gap_proposals, r.trial_promotions, r.meta_proposals_staged,
        ),
        Err(e) => format!("\n[consolidation pipeline FAILED — knowledge was still committed: {e}]\n"),
    }
}

// ── Phase 1: propose_skill ────────────────────────────────────────────────────

/// propose_skill — agent-initiated skill proposal.
fn tool_propose_skill(
    args: &Value,
    store: &Store,
    session_id: &str,
    repo_root: &Path,
) -> Result<String, String> {
    let name      = args["name"].as_str().ok_or("missing `name`")?;
    let trigger   = args.get("trigger").and_then(|v| v.as_str()).unwrap_or("");
    let procedure = args["procedure"].as_str().ok_or("missing `procedure`")?;
    let when_not  = args.get("when_not_to_use").and_then(|v| v.as_str()).unwrap_or("");
    let tools_str = args.get("tools").and_then(|v| v.as_str()).unwrap_or("");

    let tool_sequence: Vec<String> = if tools_str.is_empty() {
        vec![]
    } else {
        tools_str.split(',').map(|s| s.trim().to_string()).collect()
    };

    let proposals_dir = repo_root.join(".cortex").join("proposals");
    let prefs_path    = repo_root.join(".cortex").join("prefs.toml");
    let skills_dir    = crate::prefs::load(&prefs_path)
        .map(|p| p.skills.skills_dir)
        .unwrap_or_else(|_| crate::prefs::SkillsPrefs::default().skills_dir);

    // Write the agent's OWN authored content — never the placeholder template.
    // (A prior version silently discarded `procedure`; see anti-patterns.)
    match crate::skills::write_authored_skill_file(
        name, trigger, procedure, when_not, &tool_sequence, &proposals_dir, &skills_dir,
    ) {
        Ok(path) => {
            let _ = crate::skills::upsert_agent_candidate(
                store, name, trigger, session_id, &tool_sequence);
            let _ = crate::skills::set_skill_draft_path(store, name, &path);
            let publish = crate::cache::launcher_command(&format!("skill-approve {name}"));
            Ok(format!(
                "✓ Agent-authored skill draft written: {path}\n\
                 Name: {name}\n\
                 Trigger: {trigger}\n\
                 Your procedure text was preserved verbatim in the draft.\n\
                 To publish: {publish}"
            ))
        }
        Err(e) => Err(format!("failed to draft skill '{name}': {e}")),
    }
}

// ── Session checkpoint tools ──────────────────────────────────────────────────

/// Persist the agent's current state as a checkpoint so it can resume a task
/// after a context reset.
fn tool_set_checkpoint(
    args: &Value,
    store: &Store,
    session_id: &str,
) -> Result<String, String> {
    let objective = args["objective"].as_str().unwrap_or("").to_string();
    if objective.is_empty() {
        return Err("set_checkpoint: 'objective' is required".to_string());
    }
    let cp = crate::model::Checkpoint {
        id: None,
        objective,
        verified_evidence:     args["verified_evidence"].as_str().unwrap_or("").to_string(),
        remaining_gaps:        args["remaining_gaps"].as_str().unwrap_or("").to_string(),
        next_action:           args["next_action"].as_str().unwrap_or("").to_string(),
        prohibited_repetition: args["prohibited_repetition"].as_str().unwrap_or("").to_string(),
        session_id: Some(session_id.to_string()),
        version: 0, // computed by DB
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    match store.insert_checkpoint(&cp) {
        Ok(id) => Ok(format!("Checkpoint saved (id={id}).")),
        Err(e) => Err(format!("set_checkpoint failed: {e}")),
    }
}

/// Retrieve the latest checkpoint, optionally scoped to the current session.
fn tool_get_checkpoint(
    args: &Value,
    store: &Store,
    session_id: &str,
) -> Result<String, String> {
    let scope = args["scope"].as_str().unwrap_or("session");
    let sid = if scope == "session" { Some(session_id) } else { None };
    match store.latest_checkpoint(sid) {
        Ok(Some(cp)) => {
            let mut out = format!(
                "## Checkpoint (v{}, session: {})\n\
                 **Objective:** {}\n\
                 **Verified:** {}\n\
                 **Gaps:** {}\n\
                 **Next:** {}\n",
                cp.version,
                cp.session_id.as_deref().unwrap_or("—"),
                cp.objective, cp.verified_evidence,
                cp.remaining_gaps, cp.next_action,
            );
            if !cp.prohibited_repetition.is_empty() {
                out.push_str(&format!("**DO NOT repeat:** {}\n", cp.prohibited_repetition));
            }
            Ok(out)
        }
        Ok(None) => Ok("No checkpoint found for this session.".to_string()),
        Err(e)   => Err(format!("get_checkpoint failed: {e}")),
    }
}

// ── Memory handle tools ───────────────────────────────────────────────────────

/// Return a compact list of all pattern IDs and names, for navigation without
/// fetching full body text.
fn tool_list_memory_handles(store: &Store) -> Result<String, String> {
    let patterns = store.all_patterns()
        .map_err(|e| format!("list_memory_handles: {e}"))?;
    if patterns.is_empty() {
        return Ok("No patterns stored yet.".to_string());
    }
    let mut out = format!("{} patterns:\n", patterns.len());
    for p in &patterns {
        out.push_str(&format!(
            "  [{id}] {name} [{kind}] — {intent}\n",
            id   = p.id.unwrap_or(-1),
            name = p.name,
            kind = p.kind.as_str(),
            intent = p.intent,
        ));
    }
    Ok(out)
}

/// Return the full body of a specific pattern by ID, for on-demand expansion
/// without loading the entire pattern set.
fn tool_expand_memory(args: &Value, store: &Store) -> Result<String, String> {
    let id = match args["id"].as_i64() {
        Some(v) => v,
        None    => return Err("expand_memory: 'id' (integer) is required".to_string()),
    };
    if matches!(args["kind"].as_str(), Some("anti_pattern" | "anti_patterns" | "ap")) {
        let aps = store.all_anti_patterns().map_err(|e| format!("expand_memory: {e}"))?;
        return match aps.iter().find(|a| a.id == Some(id)) {
            Some(a) => Ok(format!(
                "### {}\n✗ wrong:   {}\n✓ correct: {}\nTags: {}\n",
                a.description, a.wrong, a.correct, a.tags.join(", ")
            )),
            None => Err(format!("No anti-pattern with id={id}")),
        };
    }
    let patterns = store.all_patterns()
        .map_err(|e| format!("expand_memory: {e}"))?;
    match patterns.iter().find(|p| p.id == Some(id)) {
        Some(p) => Ok(format!(
            "# {} [{}] — {}\n{}\n\nUses: {}\nTags: {}\n",
            p.name, p.kind.as_str(), p.intent, p.body,
            p.uses.join(", "), p.tags.join(", "),
        )),
        None => Err(format!("No pattern with id={id}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_risk, count_methods, parse_relation_filter, resolve_candidates,
                tool_get_anti_patterns};
    use rusqlite;
    use crate::cache::SessionRegistry;
    use crate::compressor::build_term_vector_str;
    use crate::model::CodeUnit;
    use crate::reasoner::simulator::RiskLevel;
    use crate::memory::Store;
    use serde_json::json;

    fn unit(id: &str, name: &str, methods: &[&str]) -> CodeUnit {
        let module_path = id.rsplit_once("::").map(|(m, _)| m).unwrap_or("").to_string();
        let compressed = if methods.is_empty() {
            format!("[struct: {name}]\n")
        } else {
            format!("[struct: {name}]\nmethods: {}\n", methods.join(" | "))
        };
        CodeUnit {
            id: id.to_string(),
            kind: "struct".into(),
            name: name.into(),
            module_path,
            summary: String::new(),
            term_vector: vec![],
            compressed,
            indexed_at: chrono::Utc::now(),
        }
    }

    fn unit_with_terms(
        id: &str,
        name: &str,
        compressed: &str,
        term_vector: Vec<(String, f32)>,
    ) -> CodeUnit {
        let module_path = id.rsplit_once("::").map(|(m, _)| m).unwrap_or("").to_string();
        CodeUnit {
            id: id.to_string(),
            kind: "struct".into(),
            name: name.into(),
            module_path,
            summary: String::new(),
            term_vector,
            compressed: compressed.to_string(),
            indexed_at: chrono::Utc::now(),
        }
    }

    /// The live index serves four `Canvas` units with 115/164/4/4 methods. Picking
    /// one silently made every `get_item("Canvas")` a coin flip.
    fn canvases() -> Vec<CodeUnit> {
        vec![
            // The fork deliberately has MORE methods than the primary, mirroring
            // the real index (synful 164 vs quartz 115).
            unit("synful::canvas::core::Canvas", "Canvas",
                 &["new", "run", "add_plugin", "grapple"]),
            unit("space_soup::canvas::Canvas", "Canvas", &["new"]),
            unit("canvas::core::Canvas", "Canvas", &["new", "run", "add_plugin"]),
        ]
    }

    /// The primary unscoped engine must outrank a scoped fork even when the fork
    /// has more methods — synful's Canvas has 164 to quartz's 115 in the real index.
    #[test]
    fn ambiguous_name_surfaces_all_candidates_primary_engine_first() {
        let units = canvases();
        let got = resolve_candidates("Canvas", "", &units);
        assert_eq!(got.len(), 3, "all candidates must be surfaced, not one");
        assert_eq!(
            got[0].id, "canvas::core::Canvas",
            "the primary unscoped engine must rank first, not the richest fork"
        );
    }

    #[test]
    fn full_unit_id_resolves_to_exactly_one() {
        let units = canvases();
        let got = resolve_candidates("canvas::core::Canvas", "", &units);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "canvas::core::Canvas");
    }

    #[test]
    fn scope_filters_to_that_project() {
        let units = canvases();
        let got = resolve_candidates("Canvas", "synful", &units);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "synful::canvas::core::Canvas");

        assert!(
            resolve_candidates("Canvas", "path_forge", &units).is_empty(),
            "an unmatched scope must return nothing, not fall back to another project"
        );
    }

    #[test]
    fn ranking_is_deterministic_for_equally_rich_units() {
        let units = vec![
            unit("b::T", "T", &["x"]),
            unit("a::T", "T", &["x"]),
        ];
        let first = resolve_candidates("T", "", &units)[0].id.clone();
        let again = resolve_candidates("T", "", &units)[0].id.clone();
        assert_eq!(first, again);
        assert_eq!(first, "a::T", "ties break lexicographically by id");
    }

    #[test]
    fn method_counting_ignores_empty_segments() {
        assert_eq!(count_methods("[struct: T]\nmethods: a | b | c\n"), 3);
        assert_eq!(count_methods("[struct: T]\n"), 0);
        assert_eq!(count_methods("[struct: T]\nmethods: a |  | b\n"), 2);
    }

    #[test]
    fn semantic_search_tool_uses_hybrid_ranking() {
        let store = crate::test_support::TempStore::new("tool_semantic_hybrid").unwrap();
        let query = "spawn plugin";

        // Identical PARTIAL vectors, so only the keyword hit can separate them.
        // With full vectors both scored 1.0 and the test passed on input order.
        let lexical_only = unit_with_terms(
            "test::lexical_only",
            "lexical_only",
            "fn lexical_only() { // spawn plugin }",
            build_term_vector_str("spawn"),
        );
        let semantic_only = unit_with_terms(
            "test::semantic_only",
            "semantic_only",
            "fn semantic_only() {}",
            build_term_vector_str("spawn"),
        );

        store.upsert_unit(&lexical_only).unwrap();
        store.upsert_unit(&semantic_only).unwrap();

        let units = vec![semantic_only, lexical_only];
        let sessions = SessionRegistry::new();
        let out = super::tool_semantic_search(
            &json!({"query": query, "limit": 5}),
            &store,
            &units,
            &sessions,
            "session-1",
        ).unwrap();

        let lexical_pos = out.find("### `lexical_only`").unwrap_or(usize::MAX);
        let semantic_pos = out.find("### `semantic_only`").unwrap_or(usize::MAX);
        assert!(
            lexical_pos < semantic_pos,
            "hybrid weighting should rank lexical-only match ahead of semantic-only match"
        );
    }

    fn ap_store(name: &str) -> Store {
        let _g = crate::test_support::TempDir::new("tools").unwrap();
        let dir = _g.path().to_path_buf();
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join(format!("{name}.db"));
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        crate::crystallizer::add_anti_pattern(&store,
            "Pool objects accumulate gravity between uses",
            "spawn from pool and set position only",
            "reset momentum on acquire",
            vec!["pool".into(), "gravity".into()]).unwrap();
        crate::crystallizer::add_anti_pattern(&store,
            "Slint Flickable reports no preferred height and collapses to zero",
            "put a Flickable in a self-sizing Rectangle",
            "give it an explicit height",
            vec!["slint".into(), "layout".into()]).unwrap();
        store
    }

    /// The combined per-session boot cost, before and after.
    ///
    /// Closeout must fold the session into the learning loop when the loop has
    /// gone stale, and must stay silent when it has not. Before this the pipeline
    /// only ran when a human typed the command, so "self-learning" had a manual
    /// trigger as its only trigger.
    #[test]
    fn closeout_runs_pipeline_only_when_stale() {
        let _g = crate::test_support::TempDir::new("stale_gate").unwrap();
        // Inside a directory, not beside it: SQLite in WAL mode leaves `-wal`
        // and `-shm` sidecars, and a fixture that removes only the `.db` leaves
        // two files behind every run.
        let tmp = _g.join("memory.db");
        let _ = std::fs::remove_file(&tmp);
        let store = Store::open(&tmp).unwrap();
        let root = std::env::temp_dir().join("cortex_stale_gate_root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".cortex")).unwrap();

        // Never run before -> stale -> the pipeline is attempted and reports.
        assert!(!super::run_pipeline_if_stale(&store, &root).is_empty());

        // Just ran -> fresh -> nothing said.
        store.conn().execute(
            "INSERT INTO annotations (topic, body, tags, added_at)
             VALUES ('consolidation-last-run', ?1, '', ?1)",
            rusqlite::params![chrono::Utc::now().to_rfc3339()],
        ).unwrap();
        assert_eq!(super::run_pipeline_if_stale(&store, &root), "");

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A cortex_suite section this cortex can update is raised even when nothing
    /// else waits, under the same header, and only then.
    #[test]
    fn an_updatable_instruction_section_is_raised_on_an_otherwise_empty_queue() {
        let g = crate::test_support::TempDir::new("review_instructions").unwrap();
        let store = Store::open(&g.join("memory.db")).unwrap();
        std::fs::write(g.join("CLAUDE.md"), "# Our own rules\n").unwrap();
        assert_eq!(super::review_block(&store, g.path()), "", "a file without a section is a choice, not work");
        // Stamped as written, but older than the section this cortex ships.
        std::fs::write(g.join("CLAUDE.md"), crate::instructions::render("## Tool routing\n\nthe old text\n")).unwrap();
        let out = super::review_block(&store, g.path());
        assert!(out.starts_with("\n\nAWAITING YOUR REVIEW\n"), "{out}");
        assert!(out.contains("CLAUDE.md: a newer cortex_suite section") && out.contains("instructions"), "{out}");
    }

    /// The review queue is the only place a human is told that something is
    /// waiting on them. It has to be silent when there is nothing, and it has to
    /// name the exact command when there is.
    #[test]
    fn review_queue_surfaces_only_real_approval_work() {
        let _g = crate::test_support::TempDir::new("review_queue").unwrap();
        // Inside a directory, not beside it: SQLite in WAL mode leaves `-wal`
        // and `-shm` sidecars, and a fixture that removes only the `.db` leaves
        // two files behind every run.
        let tmp = _g.join("memory.db");
        let _ = std::fs::remove_file(&tmp);
        let store = Store::open(&tmp).unwrap();

        // Nothing pending -> nothing printed. A banner that always shows is noise.
        assert_eq!(super::review_queue_line(&store), "");

        // An APPROVED skill is not review work; a DRAFTED one is.
        store.conn().execute(
            "INSERT INTO skill_candidates (name, status) VALUES ('already-live', 'approved')",
            [],
        ).unwrap();
        assert_eq!(super::review_queue_line(&store), "");

        store.conn().execute(
            "INSERT INTO skill_candidates (name, status) VALUES ('needs-a-human', 'drafted')",
            [],
        ).unwrap();
        let out = super::review_queue_line(&store);
        assert!(out.contains("AWAITING YOUR REVIEW"), "{out}");
        assert!(out.contains("needs-a-human"), "{out}");
        assert!(!out.contains("already-live"), "approved skills are not review work: {out}");
        // The runnable command for this platform's launcher, not a bare name the
        // user would have to translate.
        let approve = crate::cache::launcher_command("skill-approve");
        assert!(out.contains(&approve), "must name the command ({approve}): {out}");

        // Rejected proposals are settled; pending ones are not.
        store.conn().execute(
            "INSERT INTO proposals (proposal_type, content_hash, target_file, proposed_text, status)
             VALUES ('pref_note', 'h1', 'f', 't', 'rejected')",
            [],
        ).unwrap();
        assert!(!super::review_queue_line(&store).contains("proposal(s) pending"));

        store.conn().execute(
            "INSERT INTO proposals (proposal_type, content_hash, target_file, proposed_text, status)
             VALUES ('pref_note', 'h2', 'f', 't', 'pending')",
            [],
        ).unwrap();
        let out = super::review_queue_line(&store);
        assert!(out.contains("1 proposal(s) pending"), "{out}");
        let review = crate::cache::launcher_command("review-proposals");
        assert!(out.contains(&review), "must name the command ({review}): {out}");

        // A recurring failure names both ways out, runnable as printed. The old
        // hint suggested recording a trap, which never cleared the failure, and
        // offered no dismissal at all -- so it was listed at every closeout.
        let sig = "assert:assertion `left == right` failed@wire.rs";
        store.conn().execute(
            "INSERT INTO recurring_errors (signature, sample, command, seen_count) VALUES (?1, 'x', 'cargo test', 3)",
            rusqlite::params![sig],
        ).unwrap();
        let out = super::review_queue_line(&store);
        let quoted = super::shell_quote(sig);
        assert!(out.contains(&format!("--resolves {quoted}")), "{out}");
        assert!(out.contains(&crate::cache::launcher_command(&format!("recurring-dismiss {quoted}"))), "{out}");

        assert!(crate::test_signal::mark_recurring_handled(&store, sig, None).unwrap());
        assert!(!super::review_queue_line(&store).contains("recurring failure"), "a handled failure must leave the queue");

        let _ = std::fs::remove_file(&tmp);
    }

    ///     cargo test -- --ignored --nocapture measure_boot_payload
    #[test]
    #[ignore]
    fn measure_boot_payload() {
        let live = std::path::Path::new("../.cortex/memory.db");
        if !live.exists() { eprintln!("no live DB"); return; }
        let tmp = std::env::temp_dir().join("cortex_boot_measure.db");
        let _ = std::fs::remove_file(&tmp);
        std::fs::copy(live, &tmp).unwrap();
        let store = Store::open(&tmp).unwrap();

        let ap_old = super::tool_get_anti_patterns(&json!({"hint": "auditing", "detail":"full"}), &store, "m").unwrap();
        let ap_new = super::tool_get_anti_patterns(&json!({"hint": "zzz-matches-nothing"}), &store, "m").unwrap();
        let lp_old = super::tool_list_patterns(&json!({"hint": "auditing", "detail":"standard"}), &store, "m").unwrap();
        let lp_new = super::tool_list_patterns(&json!({"hint": "zzz-matches-nothing"}), &store, "m").unwrap();

        let (o, n) = (ap_old.chars().count() + lp_old.chars().count(),
                      ap_new.chars().count() + lp_new.chars().count());
        println!("\nper-session boot payload (get_anti_patterns + list_patterns)");
        println!("  before : {o:6} chars  (~{:5} tokens)", o / 4);
        println!("  after  : {n:6} chars  (~{:5} tokens)", n / 4);
        println!("  saved  : {:6} chars  (~{:5} tokens)  {:.0}%",
                 o - n, (o - n) / 4, 100.0 * (o - n) as f64 / o as f64);

        // Nothing may disappear from the listings.
        for ap in store.all_anti_patterns().unwrap() {
            assert!(ap_new.contains(&ap.description), "anti-pattern vanished: {}", ap.description);
        }
        for p in store.all_patterns().unwrap() {
            assert!(lp_new.contains(&p.name), "pattern vanished: {}", p.name);
        }
        println!("  every anti-pattern and pattern still listed\n");
        let _ = std::fs::remove_file(&tmp);
    }

    /// Measure the two tiers against the live knowledge base.
    ///
    ///     cargo test -- --ignored --nocapture measure_anti_pattern_tiers
    #[test]
    #[ignore]
    fn measure_anti_pattern_tiers() {
        let live = std::path::Path::new("../.cortex/memory.db");
        if !live.exists() { eprintln!("no live DB"); return; }
        // Copy: never open the DB the MCP server may be holding.
        let tmp = std::env::temp_dir().join("cortex_ap_measure.db");
        let _ = std::fs::remove_file(&tmp);
        std::fs::copy(live, &tmp).unwrap();
        let store = Store::open(&tmp).unwrap();
        let n = store.all_anti_patterns().unwrap().len();

        let index = tool_get_anti_patterns(&json!({"hint": "zzz-matches-nothing"}), &store, "measure").unwrap();
        let full  = tool_get_anti_patterns(&json!({"detail": "full"}), &store, "measure").unwrap();
        let hinted = tool_get_anti_patterns(
            &json!({"hint": "spawn pooled object with gravity and momentum"}),
            &store, "measure").unwrap();

        let pct = |x: usize| 100.0 * (1.0 - x as f64 / full.chars().count() as f64);
        println!("\n{n} anti-patterns in the live DB");
        println!("  detail=full  : {:6} chars (~{:5} tok)", full.chars().count(), full.chars().count()/4);
        println!("  index        : {:6} chars (~{:5} tok)  -> {:.0}% smaller",
                 index.chars().count(), index.chars().count()/4, pct(index.chars().count()));
        println!("  index + hint : {:6} chars (~{:5} tok)  -> {:.0}% smaller",
                 hinted.chars().count(), hinted.chars().count()/4, pct(hinted.chars().count()));

        // Nothing may vanish at any tier.
        for ap in store.all_anti_patterns().unwrap() {
            assert!(index.contains(&ap.description), "index dropped: {}", ap.description);
            assert!(hinted.contains(&ap.description), "hinted dropped: {}", ap.description);
        }
        println!("  all {n} descriptions present at every tier\n");
        let _ = std::fs::remove_file(&tmp);
    }

    /// The index tier may withhold remedy text. It must never withhold the
    /// existence of a trap — that is the whole safety function of this call.
    #[test]
    fn no_anti_pattern_is_ever_hidden_by_the_index_tier() {
        let store = ap_store("ap_index");
        // A hint is mandatory now; one that matches nothing yields the index tier.
        let out = tool_get_anti_patterns(
            &json!({"hint": "zzz-matches-nothing"}), &store, "s1").unwrap();
        assert!(out.contains("Pool objects accumulate gravity"));
        assert!(out.contains("Slint Flickable reports no preferred height"));
        // Count is whatever the store holds (Store::open seeds a baseline set);
        // what matters is that the header states it and both entries appear.
        let n = store.all_anti_patterns().unwrap().len();
        assert!(out.starts_with(&format!("{n} anti-pattern(s)")),
            "the header must state the true count ({n}): {out}");
    }

    /// The point of the tier: it is materially smaller than the full dump.
    #[test]
    fn the_index_tier_is_smaller_than_the_full_dump() {
        let store = ap_store("ap_size");
        let index = tool_get_anti_patterns(
            &json!({"hint": "zzz-matches-nothing"}), &store, "s1").unwrap();
        let full  = tool_get_anti_patterns(
            &json!({"hint": "auditing all entries", "detail": "full"}), &store, "s1").unwrap();
        assert!(index.len() < full.len(),
            "index {} was not smaller than full {}", index.len(), full.len());
        assert!(full.contains("reset momentum on acquire"), "full tier must carry the remedy");
    }

    /// A trap relevant to the task at hand arrives complete, without the agent
    /// having to know to ask for it.
    #[test]
    fn a_hint_expands_the_traps_that_apply_and_leaves_the_rest_indexed() {
        let store = ap_store("ap_hint");
        let out = tool_get_anti_patterns(
            &json!({"hint": "spawn a pooled enemy with gravity"}), &store, "s1").unwrap();
        assert!(out.contains("reset momentum on acquire"),
            "the matching anti-pattern must come with its remedy: {out}");
        assert!(!out.contains("give it an explicit height"),
            "an unrelated anti-pattern should stay indexed: {out}");
        assert!(out.contains("Slint Flickable reports no preferred height"),
            "...but must still be listed");
    }

    /// A hint of pure noise must not silently expand everything (or nothing
    /// useful) — stopwords and short words carry no signal.
    #[test]
    fn a_hint_of_common_words_matches_nothing() {
        let store = ap_store("ap_noise");
        let out = tool_get_anti_patterns(
            &json!({"hint": "write the new code for this"}), &store, "s1").unwrap();
        assert!(!out.contains("✗ wrong:"), "no entry should have expanded: {out}");
        for ap in store.all_anti_patterns().unwrap() {
            let opening: String = ap.description.chars().take(30).collect();
            assert!(out.contains(&opening), "with no matches, every entry stays listed ({opening}): {out}");
        }
    }

    /// The trap a hint matches comes first, before the store-order rest: in an
    /// oversized answer the host shows only the opening 2KB.
    #[test]
    fn matched_traps_come_before_everything_else() {
        let store = ap_store("ap_order");
        for i in 0..40 {
            crate::crystallizer::add_anti_pattern(&store, &format!("Unrelated trap number {i} about something else"),
                "w", "c", vec![]).unwrap();
        }
        crate::crystallizer::add_anti_pattern(&store,
            "A shadow cascade split computed from the far plane wastes resolution",
            "split from far", "split logarithmically", vec!["shadow".into(), "cascade".into()]).unwrap();
        let out = tool_get_anti_patterns(&json!({"hint": "shadow cascade split"}), &store, "s1").unwrap();
        let matched = out.find("### A shadow cascade split").expect("the matched trap expands");
        let rest = out.find("Unrelated trap number 0").expect("the rest is still listed");
        assert!(matched < rest, "matched entries lead: {out}");
    }

    /// A trap the edit guard keeps firing is listed whole, near the top, even
    /// when it shares no word with the hint: half of real firings do not.
    #[test]
    fn a_trap_the_guard_fired_lately_is_listed_whole() {
        let store = ap_store("ap_active");
        let long = "Writing to the store with epoch-integer timestamps crashes every reader that \
                    parses RFC 3339, and the crash surfaces far from the write";
        let id = crate::crystallizer::add_anti_pattern(&store, long, "w", "c", vec!["sqlite".into()]).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        for s in ["a", "b", "c"] {
            store.conn().execute(
                "INSERT INTO edit_guard_fires (session_id, anti_pattern_id, file, fired_at) VALUES (?1, ?2, 'x.rs', ?3)",
                rusqlite::params![s, id, now]).unwrap();
        }
        let out = tool_get_anti_patterns(&json!({"hint": "slint flickable layout"}), &store, "s1").unwrap();
        let section = out.find("Fired by the edit guard").expect("an active section");
        let entry = out.find(&format!("- {long} (×3)")).expect("listed whole with its count");
        assert!(section < entry && entry < out.find("Every other trap").unwrap_or(usize::MAX), "{out}");
    }

    /// Past the budget, the tail is counted in one line, not indexed by id:
    /// every entry is either listed by its opening or in the count.
    #[test]
    fn a_listing_over_budget_counts_its_tail_instead_of_indexing_it() {
        let store = ap_store("ap_budget");
        for i in 0..700 {
            crate::crystallizer::add_anti_pattern(&store,
                &format!("Filler trap {i:03} whose description runs long enough to need cutting at a clause"),
                &format!("w{i}"), "c", vec!["filler".into()]).unwrap();
        }
        let out = tool_get_anti_patterns(&json!({"hint": "pool gravity momentum"}), &store, "s1").unwrap();
        assert!(out.len() < super::LISTING_BUDGET + 1_000, "bounded: {} chars", out.len());
        assert!(!out.contains("by first tag") && !out.contains("filler #"), "no id index: {out}");
        let all = store.all_anti_patterns().unwrap();
        let (listed, unlisted): (Vec<_>, Vec<_>) = all
            .iter()
            .partition(|ap| out.contains(&ap.description.chars().take(24).collect::<String>()));
        assert!(!unlisted.is_empty(), "the test store must overflow the budget");
        let count_line = format!("\n{} more traps are not listed here", all.len() - listed.len());
        assert!(out.contains(&count_line), "every unlisted entry is counted ({count_line}): {out}");
        for ap in &unlisted {
            assert!(!out.contains(&format!("#{}", ap.id.unwrap())), "an unlisted id is printed: {out}");
        }
        let one = super::tool_expand_memory(&json!({"id": all.last().unwrap().id.unwrap(), "kind": "anti_pattern"}), &store).unwrap();
        assert!(one.contains("✗ wrong:   w699"), "{one}");
    }

    /// A trap past the budget is still logged as retrieved, exactly as one
    /// that is printed: survival scoring must not depend on the byte budget.
    #[test]
    fn a_counted_trap_is_still_logged_as_retrieved() {
        let store = ap_store("ap_budget_log");
        for i in 0..700 {
            crate::crystallizer::add_anti_pattern(&store,
                &format!("Filler trap {i:03} whose description runs long enough to need cutting at a clause"),
                "w", "c", vec!["filler".into()]).unwrap();
        }
        let out = tool_get_anti_patterns(&json!({"hint": "pool gravity momentum"}), &store, "s_log").unwrap();
        assert!(out.contains("more traps are not listed here"), "the test store must overflow: {out}");
        let logged: i64 = store.conn().query_row(
            "SELECT COUNT(DISTINCT entry_id) FROM session_retrieval_log WHERE session_id = 's_log' AND entry_table = 'anti_patterns'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(usize::try_from(logged).unwrap(), store.all_anti_patterns().unwrap().len());
    }

    /// Shortening an unrelated trap must never hide it.
    #[test]
    fn an_unrelated_trap_is_shortened_but_still_listed() {
        let store = ap_store("ap_shorten");
        let long = "Using collision layer 0 for objects silently disables dynamic-to-dynamic \
                    collision detection, because the solver treats layer 0 as unassigned";
        crate::crystallizer::add_anti_pattern(&store, long, "layer 0", "use layer 1+", vec![]).unwrap();

        let out = tool_get_anti_patterns(
            &json!({"hint": "slint flickable preferred height layout"}), &store, "s1").unwrap();
        assert!(!out.contains(long), "an unrelated long description should be cut: {out}");
        assert!(out.contains("Using collision layer 0 for objects silently disables"),
            "...but its opening must still be listed: {out}");
        assert!(out.contains("Pool objects accumulate gravity between uses"),
            "a short unrelated entry is listed whole: {out}");
        assert!(out.contains("give it an explicit height"), "the related trap still expands: {out}");
    }

    #[test]
    fn an_unrelated_pattern_gets_one_line_but_is_still_listed() {
        let store = crate::test_support::TempStore::new("lp_compact").unwrap();
        crate::crystallizer::add_pattern(&store, "shadow-map-in-group0",
            "Add a sun shadow map without exceeding max_bind_groups", "fold it into group 0",
            vec![], vec![], "procedure").unwrap();
        crate::crystallizer::add_pattern(&store, "slint-zero-size-children",
            "Diagnose invisible Slint UI as a layout fault", "check preferred height",
            vec![], vec![], "procedure").unwrap();

        let out = super::tool_list_patterns(&json!({"hint": "shadow map bind group"}), &store, "s").unwrap();
        assert!(out.contains("slint-zero-size-children — Diagnose invisible Slint UI"), "{out}");
        assert!(out.contains("## ✓ shadow-map-in-group0"), "the related pattern keeps its full entry: {out}");
    }

    #[test]
    fn recall_lists_every_match_but_prints_only_the_closest_in_full() {
        let store = crate::test_support::TempStore::new("recall_cap").unwrap();
        for i in 0..8 {
            crate::crystallizer::add_pattern(&store, &format!("shadow-pattern-{i}"),
                "shadow map intent", &format!("body {i} about the shadow map"),
                vec![], vec![], "procedure").unwrap();
        }
        let sessions = SessionRegistry::new();
        let out = super::tool_recall(&json!({"topic": "shadow map"}), &store, &[], &sessions, "s").unwrap();

        for i in 0..8 {
            assert!(out.contains(&format!("shadow-pattern-{i}")), "match {i} was dropped: {out}");
        }
        assert_eq!(out.matches("### shadow-pattern-").count(), super::RECALL_FULL_PER_SECTION);
        assert!(out.contains("expand_memory id="), "{out}");
    }

    /// The session registry outlives the client's context, so a reference must
    /// name the call that turns it back into the item -- and that call must work.
    #[test]
    fn a_session_reference_can_be_turned_back_into_the_item() {
        let store = crate::test_support::TempStore::new("refetch").unwrap();
        let units = canvases();
        let id = units[0].id.clone();
        let sessions = SessionRegistry::new();
        let args = json!({"name": id});

        let first = super::tool_get_item(&args, &store, &units, &sessions, "s").unwrap();
        let again = super::tool_get_item(&args, &store, &units, &sessions, "s").unwrap();
        assert!(again.contains(&format!("get_item name=\"{id}\" resend=true")), "{again}");

        let resent = super::tool_get_item(
            &json!({"name": id, "resend": true}), &store, &units, &sessions, "s").unwrap();
        let body = units[0].compressed.as_str();
        assert!(first.contains(body), "the first call returns the unit");
        assert!(resent.contains(body), "resend must return the whole unit again: {resent}");
    }

    #[test]
    fn a_large_unit_is_capped_at_a_line_break_with_a_pointer_to_the_whole() {
        let mut big = unit("canvas::core::Canvas", "Canvas", &[]);
        big.compressed = (0..600).map(|i| format!("method_{i}(é) -> Frame\n")).collect();
        assert!(big.compressed.len() > 10_000);

        let capped = super::cap_unit_text(&big, 4_000);
        let (kept, pointer) = capped.split_once("\n… ").expect("a pointer line");
        assert!(kept.len() <= 4_000 && big.compressed.starts_with(kept), "cut mid-line or past the cap");
        assert!(kept.ends_with("-> Frame"), "the cut must fall on a line break: {:?}", &kept[kept.len() - 20..]);
        assert!(pointer.contains("get_item name=\"canvas::core::Canvas\" resend=true"), "{pointer}");

        let small = unit("m::Small", "Small", &["a"]);
        assert_eq!(super::cap_unit_text(&small, 4_000), small.compressed, "a small unit is untouched");
    }

    #[test]
    fn opening_clause_cuts_at_a_clause_break_on_a_char_boundary() {
        let s = "A cached staleness warning outlives the condition it warns about — worse than \
                 no warning, because it teaches the reader to ignore the next one";
        assert_eq!(
            super::opening_clause(s, 90).0,
            "A cached staleness warning outlives the condition it warns about …"
        );
        let (cut, shortened) = super::opening_clause(&"é".repeat(60), 90);
        assert!(shortened && cut.ends_with(" …"), "{cut}");
        assert_eq!(super::opening_clause("short", 90), ("short".to_string(), false));
    }

    #[test]
    fn parse_relation_filter_supports_single_string() {
        let parsed = parse_relation_filter(Some(&json!("uses"))).expect("expected filter set");
        assert!(parsed.contains("uses"));
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn parse_relation_filter_supports_string_arrays_and_normalizes() {
        let parsed = parse_relation_filter(Some(&json!(["Calls", " uses ", "", null]))).expect("expected filter set");
        assert!(parsed.contains("calls"));
        assert!(parsed.contains("uses"));
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parse_relation_filter_rejects_empty_inputs() {
        assert!(parse_relation_filter(Some(&json!("   "))).is_none());
        assert!(parse_relation_filter(Some(&json!([]))).is_none());
        assert!(parse_relation_filter(None).is_none());
    }

    #[test]
    fn classify_risk_thresholds_are_stable() {
        assert_eq!(classify_risk(0, 0), RiskLevel::Low);
        assert_eq!(classify_risk(2, 0), RiskLevel::Low);
        assert_eq!(classify_risk(3, 0), RiskLevel::Medium);
        assert_eq!(classify_risk(6, 2), RiskLevel::Medium);
        assert_eq!(classify_risk(8, 0), RiskLevel::High);
        assert_eq!(classify_risk(7, 4), RiskLevel::High);
    }
}

#[cfg(test)]
mod hint_requirement_tests {
    use super::*;
    use serde_json::json;

    /// The compliance data that motivated this: across 823 real calls, every
    /// tool whose parameter was REQUIRED ran at 100%, and every tool whose hint
    /// was OPTIONAL ran at 2-5% — while the operating manual told agents to pass
    /// one, twice. The schema decided behaviour; the documentation did not.
    #[test]
    fn a_missing_hint_is_refused_with_a_runnable_retry() {
        let err = require_hint(&json!({}), "list_patterns").unwrap_err();
        assert!(err.contains("needs a `hint`"), "{err}");
        assert!(err.contains("list_patterns(hint:"), "must show the corrected call: {err}");
        assert!(err.contains("auditing all entries"),
                "must show how to legitimately review everything: {err}");
    }

    /// An empty or throwaway hint is the obvious way to satisfy a checker
    /// without saying anything, so it is refused too.
    #[test]
    fn an_empty_or_trivial_hint_does_not_satisfy_the_requirement() {
        for bad in ["", "   ", "x", "ab"] {
            assert!(require_hint(&json!({"hint": bad}), "t").is_err(),
                    "accepted a meaningless hint: {bad:?}");
        }
    }

    #[test]
    fn a_real_hint_passes_through_trimmed() {
        let got = require_hint(&json!({"hint": "  spawn a pooled enemy  "}), "t").unwrap();
        assert_eq!(got, "spawn a pooled enemy");
    }

    /// Reviewing everything stays possible — it just has to be stated, so the
    /// telemetry records what the review was for.
    #[test]
    fn an_explicit_audit_is_still_allowed() {
        assert!(require_hint(&json!({"hint": "auditing all patterns"}), "t").is_ok());
    }
}

#[cfg(test)]
mod delta_mode_tests {
    use super::*;

    fn live_store() -> Option<Store> {
        let db = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap().join(".cortex").join("memory.db");
        if !db.exists() { return None; }
        Store::open(&db).ok()
    }

    /// The number that decides whether delta mode earns its complexity: how much
    /// smaller is the SECOND call in a session than the first?
    #[test]
    fn a_repeat_call_costs_a_fraction_of_the_first() {
        let Some(store) = live_store() else { return };
        let hint = "spawn pooled enemy with gravity";

        let first = tool_get_anti_patterns(
            &serde_json::json!({ "hint": hint }), &store, "test_delta",
        ).expect("first call");

        // Everything already recorded is "unchanged" from a stamp taken now.
        let stamp = chrono::Utc::now().to_rfc3339();
        let second = tool_get_anti_patterns(
            &serde_json::json!({ "hint": hint, "since": stamp }), &store, "test_delta",
        ).expect("second call");

        let (a, b) = (first.len(), second.len());
        eprintln!(
            "get_anti_patterns  first={} bytes  repeat={} bytes  saved={:.1}%  (~{} tokens saved)",
            a, b, 100.0 * (a - b) as f64 / a as f64, (a - b) / 4,
        );
        assert!(b < a / 2, "a repeat must be at least half the size: {a} -> {b}");
    }

    /// The saving must not come out of the answer. A hint-relevant remedy is what
    /// the caller came for, so it is re-sent even when they have seen it before.
    #[test]
    fn hint_relevant_remedies_survive_the_delta() {
        let Some(store) = live_store() else { return };
        let hint = "spawn pooled enemy with gravity";
        let stamp = chrono::Utc::now().to_rfc3339();

        let full = tool_get_anti_patterns(
            &serde_json::json!({ "hint": hint }), &store, "test_delta",
        ).unwrap();
        let delta = tool_get_anti_patterns(
            &serde_json::json!({ "hint": hint, "since": stamp }), &store, "test_delta",
        ).unwrap();

        let remedies_in = |s: &str| s.matches("✓ correct:").count();
        assert_eq!(
            remedies_in(&full), remedies_in(&delta),
            "every remedy the hint matched must still be present in the delta",
        );
        assert!(remedies_in(&delta) > 0, "the fixture hint should match something");
    }

    /// A delta is only usable if the caller can get the stamp for the next one.
    #[test]
    fn every_response_carries_the_stamp_for_the_next_call() {
        let Some(store) = live_store() else { return };
        let out = tool_get_anti_patterns(
            &serde_json::json!({ "hint": "anything" }), &store, "test_delta",
        ).unwrap();
        let stamp = out.rsplit("as of ").next().unwrap().trim();
        assert!(
            chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
            "response must end with a parseable `as of` stamp, got {stamp:?}",
        );
    }

    /// Telemetry must not be starved by the saving. Only targeted retrievals feed
    /// pattern-survival scoring, so omitted entries still have to be logged.
    #[test]
    fn omitted_entries_are_still_counted_as_retrieved() {
        let Some(store) = live_store() else { return };
        let session = format!("test_telemetry_{}", std::process::id());
        let stamp = chrono::Utc::now().to_rfc3339();
        let _ = tool_get_anti_patterns(
            &serde_json::json!({ "hint": "zzz_no_match_expected", "since": stamp }),
            &store, &session,
        ).unwrap();

        // expect(), not unwrap_or(0): a query against a table that does not
        // exist would otherwise return 0 and read as a real measurement.
        let total: i64 = store.conn().query_row(
            "SELECT COUNT(*) FROM session_retrieval_log WHERE session_id = ?1",
            rusqlite::params![session], |r| r.get(0),
        ).expect("session_retrieval_log query");
        // LIVE rows only. A superseded entry is not served, so crediting it as
        // retrieved would feed survival scoring for knowledge nobody can act on.
        let recorded: i64 = store.conn().query_row(
            "SELECT COUNT(*) FROM anti_patterns WHERE superseded_by IS NULL", [], |r| r.get(0),
        ).expect("anti_patterns count");
        assert_eq!(
            total, recorded,
            "every live anti-pattern must be logged as retrieved even when omitted from the text",
        );
        let _ = store.conn().execute(
            "DELETE FROM session_retrieval_log WHERE session_id = ?1", rusqlite::params![session]);
    }
    // ── hint precision and response bounds ────────────────────────────────────

    #[test]
    fn a_hint_token_must_match_a_whole_word_not_a_substring() {
        let t = hint_tokens("resize buffer");
        // "size" must not be recovered from "resize"; that class of accidental
        // match is what expanded 61 of 193 entries on an unrelated hint.
        assert_eq!(text_hint_score("the size of the thing", &["resize".to_string()]), 0);
        assert_eq!(text_hint_score("we resize the buffer", &t), 2);
    }

    #[test]
    fn a_long_token_still_matches_its_own_plural_and_participle() {
        let t = vec!["migration".to_string()];
        assert_eq!(text_hint_score("run the migrations", &t), 1);
        assert_eq!(text_hint_score("migrating the schema", &t), 0, "not a prefix of the token");
        assert_eq!(text_hint_score("a migration ran", &t), 1);
    }

    #[test]
    fn a_short_token_does_not_get_prefix_matching() {
        // "roll" finding "controlled" and "rolled" is how a thumb question
        // returned Crystalline physics.
        assert_eq!(text_hint_score("manually controlled object", &["roll".to_string()]), 0);
        assert_eq!(text_hint_score("an axial roll", &["roll".to_string()]), 1);
    }

    #[test]
    fn a_substantial_hint_needs_two_matches_before_anything_expands() {
        let many = hint_tokens("sqlite migration column budget");
        assert!(many.len() >= 3);
        assert_eq!(hint_expand_threshold(&many), 2);
        // A short hint has nothing to spare and keeps the single-match bar.
        assert_eq!(hint_expand_threshold(&hint_tokens("grapple")), 1);
    }

    #[test]
    fn distinct_tokens_are_counted_once_however_often_they_repeat() {
        let t = hint_tokens("cache cache cache");
        assert_eq!(t.len(), 1);
        assert_eq!(text_hint_score("cache cache cache cache", &t), 1);
    }

    // ── edit guard: the tests are about staying quiet ─────────────────────────

    #[test]
    fn a_small_edit_says_nothing() {
        let Some(store) = live_store() else { return };
        let out = tool_edit_guard(
            &serde_json::json!({ "file_path": "a.rs", "added": "let x = 1;" }),
            &store,
            "test_guard_small",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(out.is_empty(), "a one-liner has no context to judge: {out}");
    }

    #[test]
    fn an_edit_that_matches_nothing_says_nothing() {
        let Some(store) = live_store() else { return };
        let prose = "the quick brown fox jumps over the lazy dog ".repeat(6);
        let out = tool_edit_guard(
            &serde_json::json!({ "file_path": "a.txt", "added": prose }),
            &store,
            "test_guard_nomatch",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(out.is_empty(), "unrelated text must be silent: {out}");
    }

    #[test]
    fn the_same_trap_is_never_raised_twice_in_one_session() {
        let Some(store) = live_store() else { return };
        let session = format!("test_guard_dedupe_{}", std::process::id());
        // Text drawn from a real recorded trap, so it scores.
        let added = "engine.setHardwareScalingLevel and createPickingRay with \
                     devicePixelRatio scaling of the canvas rect for the picking ray "
            .repeat(3);
        let args = serde_json::json!({ "file_path": "input.js", "added": added });

        let first = tool_edit_guard(&args, &store, &session, Path::new("/nonexistent")).unwrap();
        let second = tool_edit_guard(&args, &store, &session, Path::new("/nonexistent")).unwrap();
        // This runs against the LIVE store: clean up before asserting, so a
        // failure does not leave a fire and a "delivered" push behind to be
        // counted on the scoreboard as real.
        for table in ["edit_guard_fires", "push_log"] {
            let _ = store.conn().execute(
                &format!("DELETE FROM {table} WHERE session_id = ?1"),
                rusqlite::params![session],
            );
        }
        if !first.is_empty() {
            assert!(second.is_empty(), "a repeated warning trains the reader to ignore it");
            // Delivered in the one form the host shows the model.
            let v: serde_json::Value = serde_json::from_str(&first).expect("hook JSON");
            let ctx = v["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or("");
            assert!(ctx.contains("touches a recorded trap"), "{first}");
        }
    }

    /// Replay real edits through the guard, old rule vs current, on a COPY of a
    /// store. Evaluation, not a regression test: run it before changing how the
    /// guard matches, and read the output.
    ///
    ///   CORTEX_REPLAY_EDITS=edits.jsonl CORTEX_REPLAY_DB=copy.db \
    ///     cargo test replay_edit_guard -- --ignored --nocapture
    ///
    /// Each line of edits.jsonl: {"file_path", "added" | "content", ...}. The
    /// store is written to (fires, pushes), which is why it must be a copy.
    #[test]
    #[ignore]
    fn replay_edit_guard_against_real_edits() {
        let (Ok(edits), Ok(db)) =
            (std::env::var("CORTEX_REPLAY_EDITS"), std::env::var("CORTEX_REPLAY_DB"))
        else {
            eprintln!("set CORTEX_REPLAY_EDITS and CORTEX_REPLAY_DB");
            return;
        };
        let store = Store::open(std::path::Path::new(&db)).unwrap();
        let aps = store.all_anti_patterns().unwrap();
        let (mut old_fired, mut new_fired, mut same) = (0, 0, 0);
        for (i, line) in std::fs::read_to_string(&edits).unwrap().lines().enumerate() {
            let e: serde_json::Value = serde_json::from_str(line).unwrap();
            let added = e["added"].as_str().filter(|s| !s.is_empty())
                .or_else(|| e["content"].as_str()).unwrap_or("");
            // The rule as it was: most shared words, no evidence required.
            let tokens = hint_tokens(added);
            let old = if added.len() < 120 { None } else {
                aps.iter().map(|ap| {
                    let hay = format!("{} {} {}", ap.description, ap.wrong, ap.tags.join(" ")).to_lowercase();
                    (text_hint_score(&hay, &tokens), ap)
                }).filter(|(s, _)| *s >= EDIT_GUARD_MIN_SCORE).max_by_key(|(s, _)| *s)
            };
            let out = tool_edit_guard(
                &serde_json::json!({ "file_path": e["file_path"], "added": added, "format": "text" }),
                &store,
                &format!("replay_{i}_{}", std::process::id()),
                Path::new("/nonexistent"),
            ).unwrap();
            let new_id = out.split("recorded trap #").nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<i64>().ok());
            let old_id = old.and_then(|(_, ap)| ap.id);
            old_fired += old_id.is_some() as i32;
            new_fired += new_id.is_some() as i32;
            same += (old_id.is_some() && old_id == new_id) as i32;
            let file = e["file_path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("");
            let desc = |id: Option<i64>| id.and_then(|id| aps.iter().find(|a| a.id == Some(id)))
                .map(|a| a.description.chars().take(90).collect::<String>()).unwrap_or_else(|| "-".into());
            let on = out.split("matched on: ").nth(1).and_then(|s| s.split(';').next()).unwrap_or("");
            println!("{i}\t{file}\told #{:?} {}\tnew #{:?} [{on}] {}", old_id, desc(old_id), new_id, desc(new_id));
        }
        println!("old rule fired {old_fired}, new rule fired {new_fired}, same trap {same}");
    }

    #[test]
    fn a_guard_warning_asked_for_as_text_is_plain_text() {
        let store = crate::test_support::TempStore::new("guard_text").unwrap();
        crate::crystallizer::add_anti_pattern(
            &store,
            "A HUD button does nothing while zoomed because ignore_zoom objects use the base scale",
            "hit-test an ignore_zoom object against the raw pointer position from on_mouse_press",
            "convert the pointer with screen_to_virtual before hit-testing ignore_zoom objects",
            vec![],
        )
        .unwrap();
        let added = "fn on_mouse_press(pos: (f32, f32)) { // hit-test the ignore_zoom pause button \
                     against the raw pointer position without screen_to_virtual }";
        let text = tool_edit_guard(
            &serde_json::json!({ "file_path": "menu.rs", "added": added, "format": "text" }),
            &store,
            "s_text",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(text.starts_with("[cortex] menu.rs touches a recorded trap"), "{text}");
        assert!(text.contains("ignore_zoom"), "the evidence is named: {text}");
    }

    #[test]
    fn a_session_is_never_warned_more_than_the_cap() {
        assert!(EDIT_GUARD_SESSION_CAP <= 5, "beyond a handful it is wallpaper");
        assert!(
            EDIT_GUARD_MIN_SCORE > hint_expand_threshold(&hint_tokens("a b c")),
            "an unsolicited warning must clear a higher bar than an asked-for one",
        );
    }

    #[test]
    fn the_expansion_cap_is_small_enough_to_fit_the_transport() {
        // The bound that matters: 12 entries of remedy text cannot approach the
        // 71,633 chars that got list_patterns rejected outright.
        assert!(MAX_EXPANDED_ENTRIES <= 16);
        assert!(MAX_RESPONSE_CHARS < 60_000);
    }

}

#[cfg(test)]
mod walls_tool_tests {
    use super::*;

    fn store(tag: &str) -> crate::test_support::TempStore {
        crate::test_support::TempStore::new(tag).unwrap()
    }

    fn ray_query_wall(s: &Store) -> i64 {
        let out = tool_record_wall(
            &json!({
                "claim": "Hardware ray queries are unavailable on Quest 3",
                "provenance": "hardware",
                "evidence": ["inferred: July's answer assumed the Adreno 740 has no RT units"],
                "topic": ["quest", "raytracing"],
                "untested": "whether Quest's driver exposes VK_KHR_ray_query",
                "cheapest_test": "log VK_KHR_ray_query at startup (~15 min)"
            }),
            s,
        )
        .unwrap();
        assert!(out.starts_with("Recorded wall #"), "{out}");
        crate::walls::find_by_claim(s, "Hardware ray queries are unavailable on Quest 3")
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_limit_dispute_gets_the_audit_and_the_walls_on_record() {
        let s = store("walls_audit");
        let id = ray_query_wall(&s);
        let out = tool_note_challenge(
            &json!({"prompt": "what level of raytracing IS possible on the quest 3?"}),
            &s,
            "sess",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(out.contains("That disputes a limit"), "{out}");
        assert!(out.contains("Whose limit is it"), "{out}");
        assert!(out.contains("only with a new fact"), "{out}");
        assert!(out.contains(&format!("#{id} LIMIT [open · hardware]")), "the matching wall rides along: {out}");

        let plain = tool_note_challenge(&json!({"prompt": "are you sure that hook fires?"}), &s, "sess", Path::new("/nonexistent")).unwrap();
        assert!(plain.contains("Settle it by CHECKING"), "{plain}");
        assert!(!plain.contains("wall audit"), "{plain}");
    }

    #[test]
    fn settling_a_limit_dispute_needs_a_wall_and_links_both_ways() {
        let s = store("walls_resolve");
        crate::corrections::note(&s, "sess", "I believe it is more doable than you wrote off").unwrap();
        let cid: i64 = s.conn().query_row("SELECT MAX(id) FROM challenges", [], |r| r.get(0)).unwrap();
        let args = |wall: Option<i64>| {
            let mut v = json!({"id": cid, "verdict": "user_right",
                               "subject": "Ray queries on Quest are untested, not absent",
                               "evidence": "Mesa Turnip exposes accelerated ray queries on a740+"});
            if let Some(w) = wall { v["wall_id"] = json!(w); }
            v
        };
        let err = tool_resolve_challenge(&args(None), &s).unwrap_err();
        assert!(err.contains("disputes a limit"), "{err}");
        let err = tool_resolve_challenge(&args(Some(999)), &s).unwrap_err();
        assert!(err.contains("no wall #999"), "{err}");

        let wall = ray_query_wall(&s);
        let ok = tool_resolve_challenge(&args(Some(wall)), &s).unwrap();
        assert!(ok.contains(&format!("Linked to wall #{wall}")), "{ok}");
        let linked: Option<i64> = s.conn()
            .query_row("SELECT wall_id FROM challenges WHERE id = ?1", [cid], |r| r.get(0)).unwrap();
        assert_eq!(linked, Some(wall));
        assert_eq!(crate::walls::get(&s, wall).unwrap().unwrap().challenge_id, Some(cid));
    }

    #[test]
    fn an_unresolved_limit_dispute_needs_no_wall() {
        let s = store("walls_unresolved");
        crate::corrections::note(&s, "sess", "don't blindly believe coded hard limits").unwrap();
        let cid: i64 = s.conn().query_row("SELECT MAX(id) FROM challenges", [], |r| r.get(0)).unwrap();
        let out = tool_resolve_challenge(
            &json!({"id": cid, "verdict": "unresolved", "subject": "never checked", "evidence": ""}),
            &s,
        )
        .unwrap();
        assert!(out.contains("unresolved"), "{out}");
    }

    #[test]
    fn retrieval_serves_matching_walls_capped_and_with_the_base_rate() {
        let s = store("walls_section");
        for i in 0..5 {
            tool_record_wall(
                &json!({
                    "claim": format!("Quest renderer limit number {i} holds at our budget"),
                    "provenance": "budget",
                    "evidence": [{"kind": "measured", "text": "bench.py hallway view 13.9 ms", "date": "2026-09-28"}],
                    "status": if i == 0 { "moved" } else { "open" },
                    "topic": "quest,renderer",
                    "cheapest_test": "one bench.py run (~20 min)"
                }),
                &s,
            )
            .unwrap();
        }
        let section = walls_section(&s, "quest renderer budget");
        assert!(section.starts_with("\n## Walls on record\n"), "{section}");
        assert!(section.contains("Here, 1 of 1 tested limits moved"), "{section}");
        assert_eq!(section.matches(" LIMIT [").count(), WALLS_IN_CONTEXT, "{section}");
        assert!(section.contains("(+2 more"), "{section}");
        assert!(section.chars().count() <= WALLS_SECTION_CAP);
        assert_eq!(walls_section(&s, "slint scroll thumb"), "", "no match, no section");

        crate::crystallizer::add_anti_pattern(
            &s, "A renderer change that skips the bench reads as free", "ship it", "run bench.py", vec![],
        )
        .unwrap();
        let aps = tool_get_anti_patterns(&json!({"hint": "quest renderer budget"}), &s, "sess").unwrap();
        let walls_at = aps.find("## Walls on record").expect("walls in get_anti_patterns");
        assert!(walls_at < aps.rfind("as of ").unwrap(), "the as-of stamp stays last");
    }

    #[test]
    fn the_tools_enforce_provenance_and_a_new_fact_for_a_verdict() {
        let s = store("walls_rules");
        let err = tool_record_wall(
            &json!({"claim": "Splat relighting is not a Quest 3 technique", "provenance": "vibes",
                    "evidence": ["implementation: relighting papers run 30-40 FPS on desktop"],
                    "cheapest_test": "one Adreno profiler run"}),
            &s,
        )
        .unwrap_err();
        assert!(err.contains("whose limit"), "{err}");

        let wall = ray_query_wall(&s);
        let err = tool_update_wall(
            &json!({"id": wall, "status": "moved", "evidence": ["inferred: it probably works"]}),
            &s,
        )
        .unwrap_err();
        assert!(err.contains("needs a new fact"), "{err}");
        let ok = tool_update_wall(
            &json!({"id": wall, "status": "moved",
                    "evidence": [{"kind": "measured", "text": "VK_KHR_ray_query listed on the headset", "date": "2026-09-30"}]}),
            &s,
        )
        .unwrap();
        assert!(ok.contains("[moved]"), "{ok}");
        let listing = tool_get_walls(&json!({"hint": "raytracing quest"}), &s).unwrap();
        assert!(listing.contains("1 walls on record: 0 open, 0 holding, 1 moved."), "{listing}");
    }

    fn version_bound_wall(s: &Store) -> i64 {
        tool_record_wall(
            &json!({"claim": "wgpu cannot multisample a layered texture on our Quest path",
                    "provenance": "library-version", "status": "holds",
                    "evidence": [{"kind": "measured", "text": "wgpu 25 rejects array layers with MSAA", "date": "2026-09-18"}],
                    "topic": ["wgpu", "msaa"]}),
            s,
        )
        .unwrap();
        crate::walls::find_by_claim(s, "wgpu cannot multisample a layered texture on our Quest path").unwrap().unwrap()
    }

    #[test]
    fn a_manifest_edit_reopens_a_version_bound_wall_once_per_session() {
        let s = store("walls_dep_edit");
        let id = version_bound_wall(&s);
        let args = json!({"file_path": "vr_workspace/space_soup/Cargo.toml", "added": "wgpu = \"31.0.0\""});
        let out = tool_edit_guard(&args, &s, "sess", Path::new("/nonexistent")).unwrap();
        let v: Value = serde_json::from_str(&out).expect("hook JSON");
        let ctx = v["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("This edit to Cargo.toml changes `wgpu`"), "{ctx}");
        assert!(ctx.contains(&format!("wall #{id} is bound to it")), "{ctx}");
        assert_eq!(tool_edit_guard(&args, &s, "sess", Path::new("/nonexistent")).unwrap(), "", "once per wall per session");
        assert_ne!(tool_edit_guard(&args, &s, "other", Path::new("/nonexistent")).unwrap(), "", "a new session hears it again");
        let src = json!({"file_path": "src/lib.rs", "added": "let wgpu = 31;"});
        assert_eq!(tool_edit_guard(&src, &s, "third", Path::new("/nonexistent")).unwrap(), "", "only manifests count");
    }

    #[test]
    fn cargo_update_output_reopens_a_version_bound_wall() {
        let s = store("walls_dep_bash");
        let id = version_bound_wall(&s);
        let out = tool_compact_output(
            &json!({"command": "cargo update -p wgpu",
                    "stdout": "", "stderr": "    Updating crates.io index\n    Updating wgpu v30.0.1 -> v31.0.0\n"}),
            &s,
            "sess",
            Path::new("."),
        )
        .unwrap();
        assert!(out.contains(&format!("wall #{id} is bound to it")), "{out}");
        assert!(out.contains("This command changes `wgpu`"), "{out}");
    }

    #[test]
    fn retrieval_flags_an_open_wall_that_a_short_test_would_settle() {
        let s = store("walls_cheap");
        let id = ray_query_wall(&s);
        let section = walls_section(&s, "raytracing quest");
        assert!(section.contains(&format!("Cheap to settle now: #{id} (~15 min).")), "{section}");
    }

    #[test]
    fn a_wall_due_for_revisit_is_listed_for_review() {
        let s = store("walls_review");
        tool_record_wall(
            &json!({"claim": "Horizon OS blocks FastRPC to the cDSP for sideloaded apps",
                    "provenance": "platform", "status": "holds",
                    "evidence": [{"kind": "measured", "text": "dlopen refused three ways on device", "date": "2026-09-17"}],
                    "revisit_after": "2026-01-01"}),
            &s,
        )
        .unwrap();
        let block = review_queue_line(&s);
        assert!(block.contains("is due for revisit (after 2026-01-01)"), "{block}");
    }
}

#[cfg(test)]
mod loop_tool_tests {
    use super::*;

    fn store(tag: &str) -> crate::test_support::TempStore {
        crate::test_support::TempStore::new(tag).unwrap()
    }

    const TRAP: &str = "calling zorbulate_widget::frobnicate twice corrupts the widget_cache";

    fn seed(s: &Store) -> (i64, i64) {
        s.conn()
            .execute(
                "INSERT INTO anti_patterns (description, wrong, correct, tags, added_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    TRAP,
                    "zorbulate_widget::frobnicate(); zorbulate_widget::frobnicate(); widget_cache.read()",
                    "call zorbulate_widget::frobnicate once, then widget_cache.refresh()",
                    "[\"zorbulate_widget\",\"widget_cache\"]",
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        let ap = s.conn().last_insert_rowid();
        let marker = crate::markers::KnowledgeMarker::Pattern {
            name: "zorbulate-widget-refresh".into(),
            intent: "Refresh the zorbulate_widget cache after frobnicate".into(),
            body: "Call zorbulate_widget::frobnicate once, then widget_cache.refresh().".into(),
            trust: "verified".into(),
            kind: String::new(),
            uses: vec!["zorbulate_widget".into()],
            tags: vec!["zorbulate_widget".into()],
        };
        let pat = s.insert_pattern(&crate::closeout::pattern_from_marker(&marker).unwrap()).unwrap();
        (ap, pat)
    }

    /// Every path that serves knowledge, with the text it returned. `session`
    /// must differ between calls: the edit guard warns once per file per session.
    fn served(s: &Store, session: &str) -> Vec<(&'static str, String)> {
        let hint = json!({ "hint": "zorbulate_widget frobnicate widget_cache refresh" });
        let root = std::env::temp_dir();
        let sessions = SessionRegistry::new();
        vec![
            ("get_anti_patterns", tool_get_anti_patterns(&hint, s, "s").unwrap_or_default()),
            ("list_patterns", tool_list_patterns(&hint, s, "s").unwrap_or_default()),
            (
                "recall",
                tool_recall(&json!({ "topic": "zorbulate_widget frobnicate" }), s, &[], &sessions, "s").unwrap_or_default(),
            ),
            ("get_context", tool_get_context(&hint, s, &[], &root, "", "s").unwrap_or_default()),
            (
                "edit_guard",
                tool_edit_guard(
                    &json!({
                        "file_path": "src/widgets.rs",
                        // The guard ignores edits adding under 120 characters.
                        "added": "fn reload_all(widgets: &mut Widgets) {\n    zorbulate_widget::frobnicate(widgets);\n    zorbulate_widget::frobnicate(widgets);\n    let cached = widget_cache.read();\n    render(cached);\n}\n"
                    }),
                    s,
                    session,
                    Path::new("/nonexistent"),
                )
                .unwrap_or_default(),
            ),
        ]
    }

    #[test]
    fn a_retracted_entry_is_served_by_no_path_and_moves_the_cache_key() {
        let s = store("undo_paths");
        let (ap, pat) = seed(&s);
        let before = served(&s, "before");
        // Discriminating: each path serves it while it is live.
        for (path, text) in &before {
            let hit = text.contains("zorbulate") || text.contains("frobnicate");
            assert!(hit, "{path} did not serve the live entry, so this test proves nothing for it:\n{text}");
        }
        let v1 = crate::cache::compute_index_version(s.conn(), None).unwrap();
        crate::loop_ledger::retract(&s, "anti_patterns", ap, "test", "").unwrap();
        crate::loop_ledger::retract(&s, "patterns", pat, "test", "").unwrap();
        let v2 = crate::cache::compute_index_version(s.conn(), None).unwrap();
        assert_ne!(v1, v2, "retracting must move the response cache key, or cached answers keep serving it");
        for (path, text) in served(&s, "after") {
            assert!(
                !text.contains("zorbulate_widget::frobnicate twice") && !text.contains("zorbulate-widget-refresh"),
                "{path} still serves a retracted entry:\n{text}"
            );
        }
        crate::loop_ledger::restore(&s, "anti_patterns", ap).unwrap();
        assert_ne!(crate::cache::compute_index_version(s.conn(), None).unwrap(), v2, "restoring moves it back");
    }

    #[test]
    fn an_agent_noted_miss_is_recorded_with_its_source_and_gets_the_procedure() {
        let s = store("agent_miss");
        let out = tool_note_challenge(
            &json!({ "prompt": "hmm, I really doubt that part", "source": "agent" }),
            &s,
            "s1",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(out.contains("the hook's cues missed"), "{out}");
        let (cue, source): (String, String) = s
            .conn()
            .query_row("SELECT cue, source FROM challenges ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(source, "agent");
        assert_eq!(cue, crate::corrections::MISSED_LABEL);

        let out = tool_note_challenge(
            &json!({ "prompt": "surely we could get that running on the headset", "source": "agent", "limit": true }),
            &s,
            "s1",
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert!(out.contains("limit dispute"), "{out}");
        let id: i64 = s.conn().query_row("SELECT MAX(id) FROM challenges", [], |r| r.get(0)).unwrap();
        // A limit miss follows the limit rules: settling it needs a wall...
        let refused = tool_resolve_challenge(
            &json!({ "id": id, "verdict": "user_right", "subject": "it runs", "evidence": "ran it on the headset and it worked" }),
            &s,
        );
        assert!(refused.unwrap_err().contains("wall ledger"));
        // ...unless it was not a dispute after all.
        let ok = tool_resolve_challenge(
            &json!({ "id": id, "verdict": "not_a_challenge", "subject": "a question, not a dispute", "evidence": "" }),
            &s,
        )
        .unwrap();
        assert!(ok.contains("not_a_challenge"), "{ok}");
        // The hook's own heartbeat is untouched by the agent's calls.
        assert!(crate::corrections::heartbeat(&s).is_none());
    }

    #[test]
    fn a_pair_notice_rides_on_the_next_prompt_once_and_serving_shows_the_pair() {
        let s = store("pair_delivery");
        let (ap, _) = seed(&s);
        s.conn()
            .execute(
                "INSERT INTO anti_patterns (description, wrong, correct, tags, added_at) VALUES (?1, 'w', 'c', '[]', ?2)",
                params!["frobnicating a zorbulate_widget twice leaves widget_cache stale", chrono::Utc::now().to_rfc3339()],
            )
            .unwrap();
        let newer = s.conn().last_insert_rowid();
        crate::reconcile::open_pair(&s, "anti_patterns", newer, ap, 0.4, false).unwrap();
        let out = tool_note_challenge(&json!({ "prompt": "ok, carry on with the next step" }), &s, "s", Path::new("/nonexistent")).unwrap();
        assert!(out.contains("resolve_pair") && out.contains(&format!("ap:{newer}")), "{out}");
        let again = tool_note_challenge(&json!({ "prompt": "and the one after that" }), &s, "s", Path::new("/nonexistent")).unwrap();
        assert!(again.is_empty(), "announced once: {again}");
        let served = tool_get_anti_patterns(&json!({ "hint": "zorbulate_widget frobnicate widget_cache" }), &s, "s").unwrap();
        assert!(served.contains("## Not yet reconciled") && served.contains("never reconciled"), "{served}");
        let notes_at = served.find("## Not yet reconciled").unwrap();
        assert!(notes_at < served.rfind("as of ").unwrap(), "the as-of stamp stays last");
        let out = tool_resolve_pair(&json!({ "kind": "anti_patterns", "new_id": newer, "old_id": ap, "verdict": "compatible" }), &s).unwrap();
        assert!(out.contains("both stand"), "{out}");
        let served = tool_get_anti_patterns(&json!({ "hint": "zorbulate_widget frobnicate widget_cache" }), &s, "s2").unwrap();
        assert!(!served.contains("never reconciled"), "a resolved pair is not shown again");
    }

    #[test]
    fn the_capture_tool_answers_a_hook_with_nothing_and_commits_the_marker() {
        let s = store("capture_tool");
        let dir = std::env::temp_dir().join(format!("cx-{}/.claude/projects/p", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = dir.join("session.jsonl");
        let text = "[CORTEX-AP: description=\"a hook-captured trap about sprockets\" tags=\"t\"]\nwrong: a\ncorrect: b\n[/CORTEX-AP]";
        let line = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}});
        std::fs::write(&t, format!("{line}\n")).unwrap();
        let root = std::env::temp_dir();
        let out = tool_capture_markers(
            &json!({ "transcript_path": t.to_string_lossy(), "hook_event_name": "Stop" }),
            &s,
            &root,
        )
        .unwrap();
        assert_eq!(out, "", "a Stop hook must get nothing back");
        let n: i64 = s
            .conn()
            .query_row("SELECT COUNT(*) FROM anti_patterns WHERE description = 'a hook-captured trap about sprockets'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let fired: i64 = s
            .conn()
            .query_row("SELECT fired FROM hook_heartbeat WHERE hook = 'capture_markers'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fired, 1);
        // Called by hand, it reports.
        let manual = tool_capture_markers(&json!({ "transcript_path": t.to_string_lossy() }), &s, &root).unwrap();
        assert_eq!(manual, "no new markers");
        // A broken template is recorded where a person will see it.
        let bad = tool_capture_markers(&json!({ "transcript_path": "${transcript_path}", "hook_event_name": "Stop" }), &s, &root).unwrap();
        assert_eq!(bad, "");
        assert!(s.get_meta("loop.capture_error").unwrap().unwrap().contains("uninterpolated"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("cx-{}", std::process::id())));
    }
}
