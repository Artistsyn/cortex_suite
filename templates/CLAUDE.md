# Agent Operating Manual

The section between the `cortex_suite` markers is maintained by
`.cortex/cortex.sh instructions` (`.\.cortex\cortex.ps1 instructions` on
Windows): an update replaces that section and leaves the rest of this file
alone, so keep your own rules outside it. Keep the file short — a long manual
gets skimmed.

## How to work

- **Act, don't overplan.** When you have enough to act, act. Give a
  recommendation, not a survey.
- **Lead with the outcome.** First sentence is the bottom line.
- **Ground every claim.** Only report something as done if you can point to
  evidence. If it failed, say so. If you skipped a step, say that.
- **Assess, don't act uninvited.** If the user is describing a problem, the
  deliverable is your assessment. Report and stop.
- **Match effort to the task.** Deep reasoning for hard work, fast for routine.
- **Fewer, fuller calls.** Every call re-sends the whole conversation. Issue
  independent reads, searches and edits together in one message, and wait on
  long jobs with `run_in_background` or `Monitor`, never by polling (`sleep`,
  repeated `tail`/`ps` checks).
- **A limit is a claim with a provenance.** Before accepting one — including one
  you retrieved — say whose limit it is and what cheap check would move it
  (`get_walls`, the `frontier` skill).

<!-- cortex_suite:begin -->
## Tool routing — structure vs judgment

**quartz-ctx owns STRUCTURE — what the code *is*.** Parsed live from source, so
it is never stale.
- `get_source(name)` / `find_references(name)` / `get_outline(path)` —
  **instead of grep then sed/cat** for code under the indexed roots. One call
  returns a whole definition with line numbers (private items, `Type::method`,
  `a|b`, WGSL inside Rust strings), every use grouped by enclosing function
  (comments and strings only with `include_comments=true`), or a file's items
  with line ranges. Read from disk at call time.
- `search_code(pattern)` — **instead of grep/rg**, for code, logs and config
  alike: a regex (read like `grep -E`) over the roots or any `path`, matches
  grouped by file and enclosing item as `12:text` (`~` a comment line, `-`
  context), the overflow counted per file. `get_source(file, lines="120-160")`
  reads by line number (sed -n, head, tail, cat) from any text file.
- **A shell grep or `sed -n 'A,Bp'` is answered by quartz-ctx anyway.** The
  PreToolUse hook (`hooks-init`) rewrites a read-only one into
  `quartz-ctx nav`, which prints the same lines plus the item each match is in.
  In PowerShell it does the same for `Select-String` and for a `Get-Content`
  line range (`| Select-Object -Skip N -First M`, `-TotalCount`, `-Tail`,
  `(Get-Content f)[a..b]`). Anything it cannot reproduce runs untouched.
  `QX_RAW=1` in a command (`$env:QX_RAW=1;` in PowerShell) keeps the raw tool;
  `QX_HOOK=off` in Claude Code's environment turns the hook off. grep stays
  right for filtering a command's output.
- `get_api_context(hint)` — **start here for any coding task**; one budgeted
  packet of the relevant types, variants and signatures
- `get_item(name)` — full definition, including methods from every `impl` file
- `get_variants(name)` — exact variants with field types (the parameter is
  `name`, as for `get_item`)
- `search_items` / `list_items` / `find_related_types`
- `get_trait_implementations` / `get_builder_methods` / `get_return_type_usage`
- `trace_across_languages` — where one language calls another (HTTP routes joined
  to the `fetch`/`axios`/`requests` calls that hit them; wasm/FFI exports joined
  to the code importing them). **Run it before renaming or removing an endpoint**,
  and read the unmatched half of its output: a call with no route behind it, or a
  caller using a verb the route does not declare, is invisible to every
  single-language tool because neither side is wrong on its own.
- Every item carries `file:line` **plus its language and source root**, so cite it
  rather than making the reader search — and when several declarations share a
  name, `get_item` lists them all with provenance instead of guessing. Narrow with
  `language`, `origin` or `file`.
- **Read the confidence tag as a statement about the source.** No language's
  types are inferred - Rust's included; all are linked across files by name.
  `resolved` (Rust) means the language requires declared types, so a signature
  is complete as written. `name_resolved` means types appear only where the
  source declared them - an untyped JS parameter is undeclared, not missed.
  `ast_only` knows nothing beyond one file. Same-named types are listed
  together with provenance in every language: pick by `origin`/`file`.

**cortex owns JUDGMENT — what we *learned*.** DB-backed, grown from sessions.
- `get_anti_patterns(hint)` — known traps
- `list_patterns(hint)` — vetted approaches
- `get_preferences(hint)` — style and API notes
- `recall(topic)` / `semantic_search(query)` — have we solved this before?
- `get_context(hint)` — one compact packet of the above
- `query_graph` / `simulate_change` — relationships and blast radius
- `set_checkpoint(objective, ...)` / `get_checkpoint(scope)` — save and resume
  where a long task stands across compaction; `scope="any"` after a restart
- `list_memory_handles` / `expand_memory(id)` — every pattern as one line, then
  only the bodies you need
- `get_walls(hint)` / `record_wall` / `update_wall` — limits on record: whose
  limit each is, its evidence, and the cheapest test that would decide it. Check
  before accepting or declaring a limit; a verdict changes only with a new fact
  (a measurement or a dated source)
- `index_sources(add | ignore)` — code on disk the manifest does not list. A
  project is indexed by itself once a session edits or names a file in it, every
  language included; this adds one sooner, or declines one for good

**Decision rule:**
- What the code *is* → **quartz-ctx**
- What we *learned* → **cortex**
- Both in one task → run both

## The `hint` is required — say what you are doing

`get_anti_patterns`, `list_patterns` and `get_preferences` will refuse a call
without a `hint`. That is deliberate and it is not about tidiness:

1. **Tokens.** The hint decides what gets expanded. A hinted call is roughly 42%
   the size of `detail="full"` while containing the entries that actually apply.
2. **Learning.** Only a hinted retrieval counts as *targeted*, and only targeted
   retrievals feed pattern survival scoring. A hintless call taught the system
   nothing about which knowledge was worth keeping.

**Aim it at names, not intent.** Matching is on whole words; an entry must hit
**two** distinct hint tokens before it expands (one if your hint is under three
words), and at most **12** entries expand per call, closest first — the response
tells you how many were held back. Vague hints now return less, not more.

It is enforced rather than requested because requesting measurably failed:
across 823 real calls, every tool with a **required** parameter ran at 100%
compliance, and every tool where the hint was **optional** ran at 2–5% — while
this very file asked for one, twice.

Reviewing everything is still fine; just say so:
`list_patterns(hint: "auditing all patterns", detail: "full")`.

### Ask for a delta on repeat calls

Every `get_anti_patterns` response ends with an `as of <timestamp>` line. Pass it
back as `since` on your next call in the same session and unchanged entries are
counted rather than re-listed.

Measured on a 171-entry store: 25,493 bytes -> 3,113, an 87.8% saving, roughly
5,600 tokens per repeat call. Anything your hint matches is still sent in full,
so the saving comes out of repetition, not out of the answer.

The hint controls how much of each entry you see; `since` controls how many times
you see the same thing. Use both.

## Pre-code check (no trigger word needed)

Before writing any non-trivial function — anything that constructs, ticks,
spawns, or touches shared state:

1. `get_api_context(hint="<what you are about to write>")`
2. `get_anti_patterns(hint="<same>")`
3. `list_patterns(hint="<same>")`

Skip only for renames, typos and comments.

**Why:** these hold project-specific failure modes that are not in training data.
Three calls beat one debug cycle.

## Mid-task checks — the ones that get skipped

Consult memory at every "I'm not sure" moment, not only at session start.

A failed build or test that matches a recorded trap is pushed to you by the failure hook; the rows below cover what it cannot see.

| Situation | Call |
|---|---|
| Two attempts failed | STOP. `recall` / `semantic_search` before a third |
| Unfamiliar compiler error | `semantic_search <description>` before reading source |
| Compiles but behaves wrong | `recall <behaviour>` — may be a known runtime trap |
| Choosing between approaches | `list_patterns` + `get_anti_patterns` |

The most valuable lookup is the one you skip because you already feel confident.

### When you are corrected

A `UserPromptSubmit` hook watches for a message that disputes something you said
and records it as an **open question**. It exists because an agent that has just
been corrected is the worst possible witness to the fact — the record is made by
something with no stake in the outcome.

Settle it **by checking** — run the command, read the file — not from memory of
the exchange, then call:

```
resolve_challenge(id, verdict, subject, evidence)
```

- `user_right` — proposes an anti-pattern describing **how you went wrong**, which
  is the reusable part; the conclusion alone is not.
- `agent_right` — proposes a note that the claim **survived** a challenge. A
  mistaken challenge is still information, and dropping it means the same
  question gets re-litigated forever.
- `unresolved` — stores **nothing**. This is the correct answer when the question
  was never actually settled, and it is deliberately the cheapest verdict to
  reach so there is no pressure to invent one.

`evidence` is required and a verdict without it is refused. Everything raised
here is a proposal pending human review; nothing reaches memory directly.

- `not_a_challenge` — the hook fired on a message that disputed nothing. Stores
  nothing, and labels the false fire the cues are tuned from.

**When the user disputes something and no challenge reminder arrived**, the hook
missed it. Call `note_challenge(prompt=<their message>, source="agent")`, adding
`limit=true` when they disputed a limit. That records the miss (the other label
the cues learn from) and hands you the settling procedure.

### When a `[cortex]` warning arrives

Hooks put a recorded trap into your context at two moments. The first is after
an Edit or Write that shares distinctive evidence with a trap. The second is
after a build or test that fails in a way the store already knows. Read it
before your next step. If it applies, follow its fix. If it does not, ignore
it: the matching is lexical, measured at about nine in ten relevant, not
certain.

A nudge that a failure has now recurred across sessions with nothing recorded
is a request. Once you know the cause, record it with the printed
`anti-pattern add ... --resolves '<signature>'` command. That links the trap to
the failure, so the next occurrence arrives with the fix.

## Capturing what you learn

Embed markers in your responses as you discover things:

```
[CORTEX-AP: description="..." tags="..."]wrong: ...
correct: ...[/CORTEX-AP]
[CORTEX-PATTERN: name="..." intent="..." tags="..." trust="verified"]body[/CORTEX-PATTERN]
[CORTEX-CORRECTION: attempted="..." reason="..." fix="..."][/CORTEX-CORRECTION]
[CORTEX-ADR: title="..." tags="..."]Context: ... Decision: ...[/CORTEX-ADR]
[CORTEX-PREFS-NOTE: tags="..."]note[/CORTEX-PREFS-NOTE]
[CORTEX-WALL: claim="..." provenance="hardware" cheapest_test="..."]measured: what @ where @ 2026-09-30[/CORTEX-WALL]
```

A WALL records a limit. Closeout refuses one without a `provenance` (physics,
hardware, platform, library-default, library-version, our-design,
implementation, authority, budget) and at least one evidence line
`kind: text @ source @ date` (measured, vendor-doc, paper, implementation,
authority, inferred; sources need a date). An open wall must name
`cheapest_test`.

A pattern takes an optional `kind="constraint|policy|fact"` (default
`procedure`). Constraints and policies are served in their own sections ahead
of ordinary patterns in `get_context`.

`correct:` must begin its own line — the split is done per line. Written after
a literal `\n` instead, the whole body lands in `wrong` and the remedy becomes a
placeholder.

`tags` works on a pattern too. A pattern without tags is findable by its name
and intent alone.

When a task is **verifiably** complete (build passes, tests pass), end with:

```
✓ TASK COMPLETE: [one line]
Verified: [compile/test output]
Knowledge captured: [list]
```

then call `closeout_session(outcome_type="build_pass")` to log the outcome.

**Markers commit themselves.** The Stop and PreCompact hooks capture every
`[CORTEX-*]` marker from the transcript when it is written and commit it through
the same gates (`cortex hooks-init` installs them). Nothing waits for a closeout a
compaction can outrun: that lost 123 of 411 markers before 2026-09-30. A person
audits a random sample (`cortex knowledge audit`) instead of approving each
entry, and `cortex knowledge undo ap:<id>` takes any one back. `markers_text` is
optional; pass it only if `cortex knowledge status` says the capture hook has
never run.

If the audit has switched automatic commit **off** (`cortex knowledge status`),
markers are staged instead: end with "Reply KNOWLEDGE COMMITTED to commit", and
on that reply call `closeout_session(outcome_type="build_pass", inline_approve=true)`.

Tag entries so they are findable by concept, not just exact API name: include the
API name, the behaviour, the domain, and the colloquial term people actually use.
Start an anti-pattern description with **what goes wrong**, not what the feature
is.

### When your entry CORRECTS an older one, retire the old one

```
cortex anti-pattern supersede <old-id> --by <new-id>
cortex pattern       supersede <old-id> --by <new-id>
cortex anti-pattern retired          # what has been retired, and by what
```

Retired rows stay in the database as history and are never served again. Skip
this and the store accumulates contradictions and serves **both sides**: on the
reference workspace two anti-patterns about the same API, written a day apart,
said opposite things and came back in one response — so the store taught the bug
that had just been fixed. Nothing automatic can catch that, because each entry
was true when it was written and only you know which one yours replaces.

### What happens after closeout

Closeout runs the consolidation pipeline itself when the last run is more than
8h old (~4s), so clustering, skill detection, gap and survival proposals, trial
promotion and drift analysis do not depend on anyone remembering a command.

Nothing is committed to your instructions or preferences without a person.
Automatic promotion moves a proposal from `trial` to `pending` — into the review
queue, not past it.

Anything awaiting a human appears under **AWAITING YOUR REVIEW** in the closeout
report and in `get_session_health`, with the command that resolves it:

```
cortex skill-approve <name>     # publish a drafted skill
cortex skill-reject <name>      # discard it
cortex review-proposals         # pending proposals, then proposal-approve / proposal-reject <id>
cortex recurring-dismiss '<sig>' # a recurring failure that is not a trap (a real one: anti-pattern add ... --resolves '<sig>')
```

The block is silent when the queue is empty. Read a drafted skill before
approving it: a draft containing placeholder text (`[describe when...]`) is a
detector firing on a thin signal, and publishing it teaches future sessions
nothing. Approval publishes to `.claude/skills/<name>/SKILL.md` (loaded
automatically here) and to `.github/prompts/<name>.prompt.md` (invoked as
`/<name>` in Copilot Chat), so one approval covers both editors with no further
wiring.

### Freshness - what "current" means here

Answers are checked against the disk at the moment they are given. Nothing
depends on a timer, a `reindex`, a server restart or a git commit.

- **quartz-ctx** re-stats its roots before every tool call and re-parses only
  files whose size or nanosecond mtime moved (a file written within ~3 s of
  being read is content-hashed instead of trusted). An edit is visible to the
  very next call. A file that fails to parse is named on not-found answers,
  since its items are missing: `[parse error] ... their items are not served`.
- **cortex** climbs a check ladder before every code-backed answer, and before
  `get_delta`, `get_anti_patterns` and `list_patterns`: metadata -> content
  hash -> re-parse -> API facets, each rung only for what the one below could
  not clear. ~5 ms when nothing changed, ~0.3 s for an edit in a 1,000-unit
  crate. Renamed and deleted items leave the index.
- **graphify** is served through `cortex graphify-serve`, which rebuilds
  `graph.json` (~1.5 s, JSON only) and reloads graphify when the source has
  moved past it. `graphify-rs serve` alone loads the file once and never again.

`[stale index]` appears only when a refresh FAILED, naming the root and the
error. Believe it; it is not a routine banner any more.

`get_delta` answers "what changed in the API" from the index's own change
journal - no git needed, uncommitted edits included, net per item. Default
window is this session; `since` takes a time, `90m`/`2h`/`1d`, or a git ref.
Its last line says how deep the check went, which is what makes "no changes"
mean something.

An expanded pattern or anti-pattern that names code changed after it was
written carries `⚠ code it names changed since it was written: ...`. Re-verify
before relying on it, then update or supersede the entry. `knowledge-drift`
lists every such entry; closeout counts them under AWAITING YOUR REVIEW.

`reindex` still exists for a full rebuild (graph passes across every root), but
it is never needed for correct answers.

## Launcher commands

`.cortex/cortex.sh` on macOS and Linux, `.cortex/cortex.ps1` on Windows. Same
commands on both.

| | |
|---|---|
| `reindex` | full rebuild of every manifest source (never needed for correctness - see Freshness) |
| `refresh` | re-index only roots whose source changed; what the servers do before answering |
| `knowledge-drift` | patterns/anti-patterns naming code that changed after they were written |
| `deploy` | rebuild cortex without stopping the MCP server; running servers move onto the rebuild while idle |
| `reload-servers` | move running servers that predate self-updating onto the binary on disk (`--dry-run` lists them) |
| `check-mcp` | validate both MCP configs: every command resolves, no drift between hosts |
| `status` / `doctor` | store summary / pipeline health |
| `skill-status` | drafts awaiting a human |
| `fired` | which mechanisms have actually run, and which are silently idle |
| `scoreboard` | observed outcomes, repeat failures, how often agents' new Rust breaks the code rules, what reached agents, and the token bill actually paid |
| `hooks-init` | install or upgrade the Claude Code hooks (edit guard, build/test observer, challenge note); `--vscode` installs the same for VS Code Copilot |
| `instructions` | add or update the cortex_suite section of CLAUDE.md and `.github/copilot-instructions.md`, write the Rust code rules from ssnebula, leaving the rest of each file alone, and list older cortex guidance still kept elsewhere |
| `-- <args>` | pass anything straight through to the binary |

`fired` answers the one question nothing else asks: *has this ever actually
run?* This project's recurring failure has never been a broken feature — it is a
feature that was never running and looked fine. None of those could be caught by
a test, because each was individually correct.

Mechanisms designed to be silent are watched by a **heartbeat** (did the hook
run) separately from their **output** (did it find anything), because an empty
result cannot distinguish a working mechanism from an uninstalled one.

`deploy` exists because Windows blocks deleting a running executable. It renames
the live binary out of the way, which Windows does permit, so a rebuild never
requires hunting and killing the server first.

**A rebuild reaches sessions already running.** A cortex or quartz-ctx server
waiting for a request looks at its binary every two seconds. Once a rebuild has
replaced it and the new build answers an MCP handshake, the server becomes the
new build on the same connection (exec: macOS and Linux) and sends
`tools/list_changed`, so the client fetches the tool list again. No new session
is needed. The client listens only on a connection it subscribed: one opened at
session start, or reconnected with `/mcp` in a terminal session. A server that
predates this, or one Claude Code started again by itself after it exited, runs
the current code but leaves the session's tool list as it was until the session
gets a fresh connection. The desktop app cannot give it one: its `/mcp`
reconnects only remote servers, and the typed `/mcp reconnect` is refused in
app-hosted sessions, so there it takes restarting the app. `reload-servers`
moves every idle older server onto the current binary in one step. On Windows,
reconnect from the host.

## Rust code rules

New and rewritten Rust follows the generated Rust code rules in full, even
beside older code that does not; there they win over matching the surrounding
style. Code you are not otherwise changing is not refactored to fit them.

The rules load by themselves whenever a Rust file is in play:
`.claude/rules/rust-style.md` in Claude Code,
`.github/instructions/rust-style.instructions.md` in VS Code Copilot. If they
are not in your context, read `.claude/rules/rust-style.md` before writing
Rust. `cortex instructions` generates both from ssnebula's lints, so a change
goes to `ssnebula.toml` or ssnebula, never to those files.

After an edit to a Rust file, a `[ssnebula]` note lists the rules the lines
just written break; fix them before moving on. Older code in the same file is
not reported.

Error-level findings (`dbg!`) are fine while debugging but not in finished
work: `closeout_session(build_pass)` refuses while one the note reported is
still in its file, and the pre-commit hook refuses a commit that adds one.

cortex sets up each git repository it works in by itself (when it starts
serving a folder, and on the first edit in a repository): the hook goes in
`.git/hooks` and cortex's own files are listed in `.git/info/exclude`, so
nothing of cortex's is ever committed. `./.cortex/cortex.sh -- repo-setup
--all <dir>` does every repository below a folder at once.
<!-- cortex_suite:end -->

## Editing safety

- Smallest safe patch; match surrounding style (in Rust, the Rust code rules
  come first).
- No unrelated refactors, no scope expansion.
- Never `git add` / `commit` / `push` unless explicitly asked in this
  conversation.
- If unexpected external edits appear in a file you touched, pause and confirm.

## Verify before claiming

- Run the build or focused tests; report pass/fail with the actual output.
- `cargo test` builds a *separate* binary — passing tests do not mean the CLI or
  MCP server changed. Verifying behaviour through an executable needs an explicit
  `cargo build`.
- A failed build leaves the previous binary in place. Ask the artifact its
  version rather than trusting an exit code.

## Housekeeping

After changing any tool surface, **grep this file for removed tool names**. A
manual that routes to a tool which no longer exists misdirects every future
session, and nothing errors.

# Compact instructions

When compacting, keep in the summary, verbatim where it matters:
- the user's current request and every constraint or approval they gave;
- the objective, what is done and verified (with the command that proved it), and the exact next step;
- every file being edited or about to be, and why;
- open errors and failing test names, quoted exactly;
- decisions made and approaches rejected, with the reason;
- anything promised to the user and not yet done.

Drop tool output already acted on and file contents that can be re-read.
