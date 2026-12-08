
    #[test]
    fn a_marker_closed_with_another_types_tag_keeps_its_remedy() {
        let text = "[CORTEX-AP: description=\"bounce emitters miss the sky\" tags=\"bake\"]wrong: lamps only.\n\
                    correct: add the sky's irradiance to each emitter.[/CORTEX-PATTERN]\n\n\
                    [CORTEX-PATTERN: name=\"next\" intent=\"i\"]body[/CORTEX-PATTERN]";
        let ms = parse_markers(text);
        let ap = ms.iter().find_map(|m| match m {
            KnowledgeMarker::AntiPattern { correct, .. } => Some(correct.clone()),
            _ => None,
        });
        assert_eq!(ap.as_deref(), Some("add the sky's irradiance to each emitter."));
        assert!(ms.iter().any(|m| matches!(m, KnowledgeMarker::Pattern { name, .. } if name == "next")),
                "the following marker still parses");
    }

    #[test]
    fn a_marker_with_no_closing_tag_does_not_swallow_the_next_one() {
        let text = "[CORTEX-AP: description=\"one\"]wrong: a\n\
                    [CORTEX-AP: description=\"two\"]wrong: b\ncorrect: c[/CORTEX-AP]";
        let names: Vec<String> = parse_markers(text).iter().map(|m| m.display_name()).collect();
        assert!(names.contains(&"one".to_string()) && names.contains(&"two".to_string()), "{names:?}");
    }
/// Phase 0C: CORTEX-* knowledge marker parser.
///
/// Parses structured XML-like tags that agents embed in their responses:
///
///   [CORTEX-PATTERN: name="..." intent="..." trust="verified" uses="..." kind="constraint"]
///   body text
///   [/CORTEX-PATTERN]
///
///   [CORTEX-AP: description="..." tags="..."]
///   wrong: ...
///   correct: ...
///   [/CORTEX-AP]
///
///   [CORTEX-CORRECTION: attempted="..." reason="..." fix="..."][/CORTEX-CORRECTION]
///
///   [CORTEX-ADR: title="..." tags="..."]
///   Context: ...
///   [/CORTEX-ADR]
///
///   [CORTEX-PREFS-NOTE: tags="..."]
///   note text
///   [/CORTEX-PREFS-NOTE]
///
///   [CORTEX-WALL: claim="..." provenance="hardware" status="open" topic="..." untested="..." cheapest_test="..." revisit="..."]
///   measured: what was measured @ where @ 2026-09-17
///   paper: what it says (2025)
///   [/CORTEX-WALL]
///
///   [CORTEX-SKILL-CANDIDATE: name="..." trigger="..."]
///   summary text
///   [/CORTEX-SKILL-CANDIDATE]
use std::collections::HashMap;

// ── Public types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum KnowledgeMarker {
    Pattern {
        name:    String,
        intent:  String,
        body:    String,
        trust:   String,
        /// procedure (default), constraint, policy or fact -- the get_context
        /// section the pattern is served under.
        kind:    String,
        uses:    Vec<String>,
        tags:    Vec<String>,
    },
    AntiPattern {
        description: String,
        wrong:       String,
        correct:     String,
        tags:        Vec<String>,
    },
    Correction {
        attempted: String,
        reason:    String,
        fix:       String,
        tags:      Vec<String>,
    },
    Adr {
        title:   String,
        context: String,
        decision: String,
        tags:    Vec<String>,
    },
    PrefsNote {
        body: String,
        tags: Vec<String>,
    },
    SkillCandidate {
        name:    String,
        trigger: String,
        summary: String,
    },
    /// A limit, with whose limit it is and its evidence. Validated at commit by
    /// the same rules as record_wall, and refused with the reason if it fails.
    Wall(crate::walls::NewWall),
}

impl KnowledgeMarker {
    /// Short marker-type label for DB storage.
    pub fn marker_type(&self) -> &'static str {
        match self {
            KnowledgeMarker::Pattern { .. }        => "pattern",
            KnowledgeMarker::AntiPattern { .. }    => "anti_pattern",
            KnowledgeMarker::Correction { .. }     => "correction",
            KnowledgeMarker::Adr { .. }            => "adr",
            KnowledgeMarker::PrefsNote { .. }      => "prefs_note",
            KnowledgeMarker::SkillCandidate { .. } => "skill_candidate",
            KnowledgeMarker::Wall(_)               => "wall",
        }
    }

    /// Primary name for the marker (used in summaries).
    pub fn display_name(&self) -> String {
        match self {
            KnowledgeMarker::Pattern { name, .. }        => name.clone(),
            KnowledgeMarker::AntiPattern { description, .. } => description.chars().take(60).collect(),
            KnowledgeMarker::Correction { attempted, .. } => attempted.chars().take(60).collect(),
            KnowledgeMarker::Adr { title, .. }           => title.clone(),
            KnowledgeMarker::PrefsNote { body, .. }      => body.chars().take(60).collect(),
            KnowledgeMarker::SkillCandidate { name, .. } => name.clone(),
            KnowledgeMarker::Wall(w)                     => w.claim.chars().take(60).collect(),
        }
    }
}

// ── Parser ────────────────────────────────────────────────────────────────────

/// Parse all CORTEX-* markers from arbitrary text (typically an assistant response).
pub fn parse_markers(text: &str) -> Vec<KnowledgeMarker> {
    parse_markers_with_raw(text).into_iter().map(|(m, _)| m).collect()
}

/// `parse_markers`, also returning each marker's source text exactly as
/// written, so a marker captured from a transcript can be committed later, or
/// traced back, without re-deriving it from the parsed fields.
pub fn parse_markers_with_raw(text: &str) -> Vec<(KnowledgeMarker, String)> {
    let mut results = Vec::new();

    let marker_types = [
        "CORTEX-PATTERN",
        "CORTEX-AP",
        "CORTEX-CORRECTION",
        "CORTEX-ADR",
        "CORTEX-PREFS-NOTE",
        "CORTEX-SKILL-CANDIDATE",
        "CORTEX-WALL",
    ];

    for mtype in &marker_types {
        let open_prefix = format!("[{}:", mtype);
        let close_tag   = format!("[/{}]", mtype);

        let mut search_from = 0usize;
        while let Some(open_pos) = find_case_insensitive(text, &open_prefix, search_from) {
            // Find the closing `]` of the opening tag, ignoring any that sit
            // inside a quoted attribute value.
            let Some(header_end) = find_header_end(&text[open_pos..]) else { break; };
            let header_end_abs = open_pos + header_end;

            // Extract the attribute string: text between ":" and "]".
            let attr_start = open_pos + open_prefix.len();
            let attrs_str  = &text[attr_start..header_end_abs];
            let attrs      = parse_attrs(attrs_str);

            // Find the closing tag.
            let body_start = header_end_abs + 1;
            let close_pos  = find_case_insensitive(text, &close_tag, body_start);
            // A marker closed with ANOTHER type's tag (`[CORTEX-AP ...]
            // ... [/CORTEX-PATTERN]`) used to lose everything after its first
            // line, remedy included: an anti-pattern was stored with the
            // placeholder "see body above" while its real remedy sat in the
            // transcript. Accept any closing tag that comes before the next
            // marker opens.
            let next_open = find_case_insensitive(text, "[CORTEX-", body_start).unwrap_or(text.len());
            let close_pos = close_pos.filter(|&cp| cp <= next_open).map(|cp| (cp, close_tag.len())).or_else(|| {
                find_case_insensitive(text, "[/CORTEX-", body_start)
                    .filter(|&cp| cp < next_open)
                    .and_then(|cp| text[cp..].find(']').map(|end| (cp, end + 1)))
            });
            let (body, next_search) = if let Some((cp, close_len)) = close_pos {
                let body = unescape_flattened_body(text[body_start..cp].trim());
                (body, cp + close_len)
            } else {
                // No closing tag — take the rest of the line as body.
                let end = text[body_start..].find('\n')
                    .map(|n| body_start + n)
                    .unwrap_or(text.len());
                (unescape_flattened_body(text[body_start..end].trim()), end)
            };

            if let Some(marker) = build_marker(mtype, &attrs, &body) {
                results.push((marker, text[open_pos..next_search].to_string()));
            }

            search_from = next_search;
        }
    }

    results
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Byte offset of the `]` that closes a marker's opening tag.
///
/// A naive `find(']')` truncates any attribute whose value legitimately contains
/// a bracket — and since attributes after the truncation point are lost too, the
/// entry lands with a half-written description and **no tags at all**, silently.
/// That really happened: an anti-pattern documenting the regex `[a-z_]+` was
/// stored as "Rust field-name regexes using [a-z_" with its tags dropped.
///
/// So track quote state and only accept a bracket outside a quoted value. If the
/// quotes turn out to be unbalanced, fall back to the first bracket rather than
/// swallowing the rest of the document.
fn find_header_end(s: &str) -> Option<usize> {
    let mut in_quotes = false;
    for (i, ch) in s.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ']' if !in_quotes => return Some(i),
            // A marker header is a single line; a newline means the quotes never
            // closed, so stop guessing and use the naive result.
            '\n' if in_quotes => return s.find(']'),
            _ => {}
        }
    }
    s.find(']')
}

/// Restore the newlines in a body that arrived as a single flattened line.
///
/// NARROW ON PURPOSE. A body carrying literal `\n` sequences AND no real
/// newline is one whose line breaks were escaped in transit -- for an
/// anti-pattern that is fatal, because the `wrong:` / `correct:` split is done
/// per line, so the whole body lands in `wrong` and the remedy becomes a
/// placeholder. Three entries in this store are in exactly that state.
///
/// But a body that HAS real newlines and also mentions `\n` is almost certainly
/// talking about escape sequences -- one of the anti-patterns here is precisely
/// about a newline escape becoming a real newline in a heredoc. Rewriting that
/// would destroy the thing it documents. So the flattening is only undone when
/// there is nothing to lose: no real newline present at all.
fn unescape_flattened_body(body: &str) -> String {
    if body.contains('\n') || !body.contains("\\n") {
        return body.to_string();
    }
    unescape(body)
}

/// Offset of the first `"` that is not escaped.
fn closing_quote(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(i),
            _ => {}
        }
    }
    None
}

fn find_case_insensitive(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let lower_h = haystack.to_lowercase();
    let lower_n = needle.to_lowercase();
    lower_h[from..].find(&lower_n).map(|p| from + p)
}

/// Undo the escaping a value picks up in transit.
///
/// `\"` and `\\` come back as themselves; `\n` and `\t` become real
/// whitespace. Anything else keeps its backslash, so a Windows path or a regex
/// in a description survives being stored.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Does this attribute string use `\"` as its delimiter rather than `"`?
///
/// It does when the marker crossed a JSON boundary, which is what happens on
/// every host that passes marker text through an MCP tool argument. Every quote
/// in the document arrives escaped, so `description=\"...\"` never matches the
/// quoted branch below, falls through to the UNQUOTED one, and yields the first
/// whitespace-delimited token -- after which the attributes that followed are
/// gone too. That is how a description came to be stored as the two characters
/// `\"A`, with its tags dropped to nothing and the tool reporting success.
fn is_wholly_escaped(attrs: &str) -> bool {
    if !attrs.contains("\\\"") {
        return false;
    }
    // A bare quote that is not preceded by a backslash means the string mixes
    // both forms, and guessing at that point would do more harm than leaving it.
    let bytes = attrs.as_bytes();
    !bytes.iter().enumerate().any(|(i, &b)| b == b'"' && (i == 0 || bytes[i - 1] != b'\\'))
}

/// Parse `key="value" key2="value2"` attribute string into a HashMap.
/// Handles both `key="value"` and `key=value` (no quotes) forms.
fn parse_attrs(attrs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let normalised;
    let attrs = if is_wholly_escaped(attrs) {
        normalised = attrs.replace("\\\"", "\"");
        normalised.as_str()
    } else {
        attrs
    };
    let mut remaining = attrs.trim();

    while !remaining.is_empty() {
        // Skip whitespace
        remaining = remaining.trim_start();
        if remaining.is_empty() { break; }

        // Find the '='
        let Some(eq_pos) = remaining.find('=') else { break; };
        let key = remaining[..eq_pos].trim().to_lowercase();
        remaining = &remaining[eq_pos + 1..];

        let value = if remaining.starts_with('"') {
            // Quoted value. The closing quote is the first one NOT preceded by a
            // backslash -- a bare `find('"')` stops at an escaped quote inside
            // the value and truncates it, taking every later attribute with it.
            let inner = &remaining[1..];
            let end = closing_quote(inner).unwrap_or(inner.len());
            let v = unescape(&inner[..end]);
            remaining = if end + 1 < inner.len() { &inner[end + 1..] } else { "" };
            v
        } else {
            // Unquoted — read until whitespace or end.
            let end = remaining.find([' ', '\t', '\n', '\r'])
                .unwrap_or(remaining.len());
            let v = remaining[..end].trim().to_string();
            remaining = &remaining[end..];
            v
        };

        if !key.is_empty() {
            map.insert(key, value);
        }
    }

    map
}

/// Build a typed KnowledgeMarker from parsed attributes and body.
fn build_marker(mtype: &str, attrs: &HashMap<String, String>, body: &str) -> Option<KnowledgeMarker> {
    let get = |k: &str| attrs.get(k).cloned().unwrap_or_default();

    match mtype.to_uppercase().as_str() {
        "CORTEX-PATTERN" => {
            let name = get("name");
            let intent = get("intent");
            if name.is_empty() && intent.is_empty() && body.is_empty() { return None; }
            let uses_str = get("uses");
            let uses = if uses_str.is_empty() {
                vec![]
            } else {
                uses_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            let tags_str = get("tags");
            let tags = if tags_str.is_empty() {
                vec![]
            } else {
                tags_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            Some(KnowledgeMarker::Pattern {
                name: if name.is_empty() { "unnamed-pattern".to_string() } else { name },
                intent: if intent.is_empty() { body.chars().take(80).collect() } else { intent },
                body: body.to_string(),
                trust: if get("trust").is_empty() { "annotated".to_string() } else { get("trust") },
                kind: get("kind"),
                uses,
                tags,
            })
        }
        "CORTEX-AP" => {
            // Body may contain "wrong: ...\ncorrect: ..." or standalone text.
            let description = get("description");
            if description.is_empty() && body.is_empty() { return None; }
            let (wrong, correct) = parse_wrong_correct(body);
            let tags_str = get("tags");
            let tags = if tags_str.is_empty() {
                vec![]
            } else {
                tags_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            Some(KnowledgeMarker::AntiPattern {
                description: if description.is_empty() { body.chars().take(200).collect() } else { description },
                wrong,
                correct,
                tags,
            })
        }
        "CORTEX-CORRECTION" => {
            let attempted = get("attempted");
            let reason    = get("reason");
            let fix       = get("fix");
            if attempted.is_empty() && body.is_empty() { return None; }
            let tags_str = get("tags");
            let tags = if tags_str.is_empty() {
                vec![]
            } else {
                tags_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            Some(KnowledgeMarker::Correction {
                attempted: if attempted.is_empty() { body.chars().take(200).collect() } else { attempted },
                reason,
                fix,
                tags,
            })
        }
        "CORTEX-ADR" => {
            let title = get("title");
            if title.is_empty() && body.is_empty() { return None; }
            let tags_str = get("tags");
            let tags = if tags_str.is_empty() {
                vec![]
            } else {
                tags_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            // Try to split body into context/decision lines.
            let (ctx, decision) = parse_adr_body(body);
            Some(KnowledgeMarker::Adr {
                title: if title.is_empty() { body.chars().take(80).collect() } else { title },
                context: ctx,
                decision,
                tags,
            })
        }
        "CORTEX-PREFS-NOTE" => {
            if body.is_empty() { return None; }
            let tags_str = get("tags");
            let tags = if tags_str.is_empty() {
                vec![]
            } else {
                tags_str.split(',').map(|s| s.trim().to_string()).collect()
            };
            Some(KnowledgeMarker::PrefsNote {
                body: body.to_string(),
                tags,
            })
        }
        "CORTEX-SKILL-CANDIDATE" => {
            let name    = get("name");
            let trigger = get("trigger");
            if name.is_empty() && body.is_empty() { return None; }
            Some(KnowledgeMarker::SkillCandidate {
                name: if name.is_empty() { "unnamed-skill".to_string() } else { name },
                trigger,
                summary: body.to_string(),
            })
        }
        "CORTEX-WALL" => {
            let claim = get("claim");
            if claim.is_empty() && body.is_empty() { return None; }
            // Evidence from the `evidence` attribute (`;`-separated) and from
            // body lines of the form `kind: text @ source @ date`.
            let evidence: Vec<_> = get("evidence")
                .split(';')
                .chain(body.lines())
                .filter_map(crate::walls::parse_evidence_line)
                .collect();
            let first = |keys: &[&str]| {
                keys.iter().map(|k| get(k)).find(|v| !v.is_empty()).unwrap_or_default()
            };
            let topic = first(&["topic", "tags"]);
            Some(KnowledgeMarker::Wall(crate::walls::NewWall {
                claim: if claim.is_empty() { body.lines().next().unwrap_or("").to_string() } else { claim },
                provenance: get("provenance"),
                evidence,
                status: Some(get("status")).filter(|s| !s.is_empty()),
                topic: if topic.is_empty() { vec![] } else { vec![topic] },
                untested: get("untested"),
                cheapest_test: first(&["cheapest_test", "cheapest-test", "test"]),
                revisit_when: first(&["revisit", "revisit_when"]),
                revisit_after: Some(get("revisit_after")).filter(|s| !s.is_empty()),
                challenge_id: first(&["challenge", "challenge_id"]).trim_start_matches('#').parse().ok(),
                links: get("links"),
            }))
        }
        _ => None,
    }
}

/// Parse "wrong: ...\ncorrect: ..." lines from CORTEX-AP body.
pub(crate) fn parse_wrong_correct(body: &str) -> (String, String) {
    let mut wrong   = String::new();
    let mut correct = String::new();
    let mut in_wrong   = false;
    let mut in_correct = false;

    for line in body.lines() {
        let lower = line.to_lowercase();
        if lower.starts_with("wrong:") {
            wrong = line[6..].trim().to_string();
            in_wrong = true; in_correct = false;
        } else if lower.starts_with("correct:") {
            correct = line[8..].trim().to_string();
            in_correct = true; in_wrong = false;
        } else if in_wrong && !line.trim().is_empty() {
            wrong.push('\n');
            wrong.push_str(line);
        } else if in_correct && !line.trim().is_empty() {
            correct.push('\n');
            correct.push_str(line);
        }
    }

    if wrong.is_empty() { wrong = body.chars().take(200).collect(); }
    if correct.is_empty() { correct = "see body above".to_string(); }
    (wrong, correct)
}

/// Parse ADR body looking for "Context:" and "Decision:" prefixes.
fn parse_adr_body(body: &str) -> (String, String) {
    let mut ctx      = String::new();
    let mut decision = String::new();
    let mut mode     = "context";

    for line in body.lines() {
        let lower = line.to_lowercase();
        if lower.starts_with("context:") || lower.starts_with("context: ") {
            ctx = line[8..].trim().to_string();
            mode = "context";
        } else if lower.starts_with("decision:") || lower.starts_with("decision: ") {
            decision = line[9..].trim().to_string();
            mode = "decision";
        } else if mode == "context" && !line.trim().is_empty() {
            if !ctx.is_empty() { ctx.push(' '); }
            ctx.push_str(line.trim());
        } else if mode == "decision" && !line.trim().is_empty() {
            if !decision.is_empty() { decision.push(' '); }
            decision.push_str(line.trim());
        }
    }

    if ctx.is_empty() { ctx = body.chars().take(400).collect(); }
    if decision.is_empty() { decision = "see context".to_string(); }
    (ctx, decision)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {

    #[test]
    fn a_wall_marker_reads_attributes_and_evidence_lines_even_json_escaped() {
        let text = "[CORTEX-WALL: claim=\"Probe arrays cap at 256 layers\" provenance=\"library-default\" \
                    status=\"moved\" topic=\"quest,probes\" evidence=\"measured: Adreno 740 reports 2048 @ 2026-09-24\"]\n\
                    vendor-doc: wgpu downlevel_defaults is 256 @ docs.rs @ 2026\n[/CORTEX-WALL]";
        for input in [text.to_string(), text.replace('"', "\\\"")] {
            let markers = parse_markers(&input);
            let Some(KnowledgeMarker::Wall(w)) = markers.first() else { panic!("no wall in {input}") };
            assert_eq!(w.claim, "Probe arrays cap at 256 layers");
            assert_eq!(w.provenance, "library-default");
            assert_eq!(w.status.as_deref(), Some("moved"));
            assert_eq!(w.evidence.len(), 2, "{:?}", w.evidence);
            assert_eq!(w.evidence[0].date, "2026-09-24");
            assert_eq!((w.evidence[1].source.as_str(), w.evidence[1].date.as_str()), ("docs.rs", "2026"));
        }
    }

    use super::*;

    #[test]
    fn parse_pattern_marker() {
        let text = r#"Some text before.

[CORTEX-PATTERN: name="gif-compose" intent="Compose GIF delta frames" trust="verified" uses="AnimatedSprite"]
Blit each frame's pixels onto a running canvas_buf.
[/CORTEX-PATTERN]

More text."#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1);
        match &markers[0] {
            KnowledgeMarker::Pattern { name, intent, trust, .. } => {
                assert_eq!(name, "gif-compose");
                assert_eq!(intent, "Compose GIF delta frames");
                assert_eq!(trust, "verified");
            }
            _ => panic!("expected Pattern"),
        }
    }

    /// Without this attribute nothing could ever set a pattern's kind, so the
    /// CONSTRAINTS and POLICIES sections of get_context were unreachable.
    #[test]
    fn parse_pattern_marker_kind() {
        let text = r#"[CORTEX-PATTERN: name="no-direct-db-writes" intent="i" kind="constraint"]body[/CORTEX-PATTERN]"#;
        match &parse_markers(text)[0] {
            KnowledgeMarker::Pattern { kind, .. } => assert_eq!(kind, "constraint"),
            _ => panic!("expected Pattern"),
        }
    }

    #[test]
    fn parse_anti_pattern_marker() {
        let text = r#"[CORTEX-AP: description="No .frame() method on AnimatedSprite" tags="AnimatedSprite,frame"]
wrong: animated_sprite.frame(3)
correct: decode GIF manually into Vec<Arc<RgbaImage>>
[/CORTEX-AP]"#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1);
        match &markers[0] {
            KnowledgeMarker::AntiPattern { description, wrong, correct, tags } => {
                assert!(description.contains("frame"));
                assert!(wrong.contains("frame(3)"));
                assert!(correct.contains("decode"));
                assert!(tags.contains(&"AnimatedSprite".to_string()));
            }
            _ => panic!("expected AntiPattern"),
        }
    }

    #[test]
    fn parse_correction_marker() {
        let text = r#"[CORTEX-CORRECTION: attempted="Used raw frame.buffer" reason="delta-encoded" fix="blit onto canvas_buf"][/CORTEX-CORRECTION]"#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1);
        match &markers[0] {
            KnowledgeMarker::Correction { attempted, reason, fix, .. } => {
                assert!(attempted.contains("frame.buffer"));
                assert!(reason.contains("delta"));
                assert!(fix.contains("canvas_buf"));
            }
            _ => panic!("expected Correction"),
        }
    }

    #[test]
    fn parse_multiple_markers_in_one_text() {
        let text = "[CORTEX-AP: description=\"test\"][/CORTEX-AP] [CORTEX-PREFS-NOTE: tags=\"a\"]a note[/CORTEX-PREFS-NOTE]";
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 2);
    }

    #[test]
    fn empty_text_yields_no_markers() {
        assert!(parse_markers("no markers here").is_empty());
    }

    #[test]
    fn attrs_parse_correctly() {
        let attrs = parse_attrs(r#"name="hello world" trust="verified" tags="a,b,c""#);
        assert_eq!(attrs["name"], "hello world");
        assert_eq!(attrs["trust"], "verified");
        assert_eq!(attrs["tags"], "a,b,c");
    }
}

#[cfg(test)]
mod bracket_in_attribute_tests {
    use super::*;

    /// Regression: the real marker that was corrupted in production.
    #[test]
    fn a_bracket_inside_a_quoted_value_does_not_truncate_the_header() {
        let text = r#"[CORTEX-AP: description="Rust field-name regexes using [a-z_]+ silently skip fields containing digits" tags="regex,rust,parsing"]wrong: grep -E "pub [a-z_]+:"
correct: use [a-z_0-9]+[/CORTEX-AP]"#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1, "marker should parse");
        match &markers[0] {
            KnowledgeMarker::AntiPattern { description, tags, .. } => {
                assert!(
                    description.contains("silently skip fields containing digits"),
                    "description truncated at the bracket: {description}"
                );
                assert_eq!(tags, &vec!["regex".to_string(), "rust".to_string(), "parsing".to_string()],
                           "tags after a bracketed value must survive");
            }
            other => panic!("expected an anti-pattern, got {other:?}"),
        }
    }

    #[test]
    fn brackets_in_several_attributes_and_in_the_body_all_survive() {
        let text = r#"[CORTEX-PATTERN: name="glob-[abc]" intent="match [a-z] ranges" trust="verified" uses="regex"]body with [brackets] here[/CORTEX-PATTERN]"#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1);
        match &markers[0] {
            KnowledgeMarker::Pattern { name, intent, body, .. } => {
                assert_eq!(name, "glob-[abc]");
                assert_eq!(intent, "match [a-z] ranges");
                assert_eq!(body, "body with [brackets] here");
            }
            other => panic!("expected a pattern, got {other:?}"),
        }
    }

    /// Ordinary markers must be unaffected.
    #[test]
    fn markers_without_brackets_parse_exactly_as_before() {
        let text = r#"[CORTEX-AP: description="plain description" tags="a,b"]wrong: x
correct: y[/CORTEX-AP]"#;
        let markers = parse_markers(text);
        assert_eq!(markers.len(), 1);
        match &markers[0] {
            KnowledgeMarker::AntiPattern { description, wrong, correct, tags } => {
                assert_eq!(description, "plain description");
                assert!(wrong.contains('x'));
                assert!(correct.contains('y'));
                assert_eq!(tags.len(), 2);
            }
            other => panic!("expected an anti-pattern, got {other:?}"),
        }
    }

    /// An unbalanced quote must not swallow the rest of the transcript.
    #[test]
    fn an_unclosed_quote_falls_back_instead_of_consuming_everything() {
        let text = "[CORTEX-AP: description=\"oops unclosed tags=\"x\"]wrong: a\ncorrect: b[/CORTEX-AP]\nlater text";
        let markers = parse_markers(text);
        assert!(markers.len() <= 1, "must not run away past the marker");
    }
}

#[cfg(test)]
mod escaping_tests {
    use super::*;

    fn ap(text: &str) -> (String, Vec<String>, String, String) {
        match parse_markers(text).into_iter().next() {
            Some(KnowledgeMarker::AntiPattern { description, tags, wrong, correct }) => {
                (description, tags, wrong, correct)
            }
            other => panic!("expected an anti-pattern, got {other:?}"),
        }
    }

    #[test]
    fn a_wholly_escaped_header_is_read_as_written() {
        // What arrives on every host that passes marker text through an MCP
        // tool argument: the JSON boundary escapes every quote in the document.
        // This used to store the description as `\"A` and drop the tags, while
        // reporting success -- so the entry reached the store meaning nothing.
        let (d, t, w, c) = ap(
            "[CORTEX-AP: description=\\\"A real description here\\\"              tags=\\\"alpha,beta\\\"]wrong: x\ncorrect: y[/CORTEX-AP]",
        );
        assert_eq!(d, "A real description here");
        assert_eq!(t, vec!["alpha", "beta"]);
        assert_eq!(w, "x");
        assert_eq!(c, "y");
    }

    #[test]
    fn a_quote_inside_a_value_does_not_end_it() {
        // The old code's comment said "find closing quote (not escaped)" and
        // the code was a bare find('"'), so the value stopped at the escape and
        // every attribute after it was lost.
        let (d, t, _, _) = ap(
            "[CORTEX-AP: description=\"He said \\\"no\\\" loudly\"              tags=\"alpha,beta\"]wrong: x\ncorrect: y[/CORTEX-AP]",
        );
        assert_eq!(d, "He said \"no\" loudly");
        assert_eq!(t, vec!["alpha", "beta"], "the attributes after the escape survived");
    }

    #[test]
    fn a_flattened_body_gets_its_wrong_and_correct_halves_back() {
        // Three entries in this store are stranded like this: the remedy is
        // present but the split never ran, so `correct` is a placeholder.
        let (_, _, w, c) = ap(
            "[CORTEX-AP: description=\"ok\" tags=\"a\"]wrong: do the bad thing\\ncorrect: do the good thing[/CORTEX-AP]",
        );
        assert_eq!(w, "do the bad thing");
        assert_eq!(c, "do the good thing");
    }

    #[test]
    fn a_body_that_is_about_escape_sequences_is_left_alone() {
        // THE CASE THE NARROW RULE PROTECTS. One anti-pattern here documents a
        // newline escape becoming a real newline in a heredoc; rewriting its
        // `\n` would destroy the thing it exists to record. A body with real
        // newlines is never touched.
        let (_, _, w, c) = ap(
            "[CORTEX-AP: description=\"ok\" tags=\"a\"]wrong: writing \\n in a heredoc\ncorrect: keep \\n as two characters[/CORTEX-AP]",
        );
        assert!(w.contains("\\n"), "the escape was rewritten: {w:?}");
        assert!(c.contains("\\n"), "the escape was rewritten: {c:?}");
    }

    #[test]
    fn a_bracket_in_a_value_still_survives() {
        // Already fixed before this change; asserted so it stays fixed.
        let (d, t, _, _) = ap(
            "[CORTEX-AP: description=\"regex [a-z_]+ skips digits\"              tags=\"regex,rust\"]wrong: x\ncorrect: y[/CORTEX-AP]",
        );
        assert_eq!(d, "regex [a-z_]+ skips digits");
        assert_eq!(t, vec!["regex", "rust"]);
    }

    #[test]
    fn a_windows_path_keeps_its_backslashes() {
        // `unescape` only recognises the sequences it means to; anything else
        // keeps its backslash, or every path in the store would be mangled.
        let (d, _, _, _) = ap(
            "[CORTEX-AP: description=\"fails on src\\import\\chunk.rs\"              tags=\"a\"]wrong: x\ncorrect: y[/CORTEX-AP]",
        );
        assert_eq!(d, "fails on src\\import\\chunk.rs");
    }
}
