# rune

A coding agent whose conversation and world are versioned together. Both share one state id: an event in a
content-addressed DAG. Every event snapshots the worktree and is attributed by construction. The
conversation is a fold over the same events, so a rewind or fork moves the messages and the files at once.

## Agent loop

```sh
export ANTHROPIC_API_KEY=…        # or: RUNE_API=openai RUNE_BASE_URL=http://gateway:8788 (chat/completions)
rune doctor                       # what works on this machine (git, namespaces, overlays, model endpoint)
rune chat                         # new session (default mode: ask before outside-world actions)
rune chat -r                      # resume the latest session in this worktree
rune run "fix the failing test"   # one request, then exit (default mode: dry)
rune transcript                   # the conversation exactly as the model will see it next
rune verify                       # re-render every sent request from the record, compare bytes
```

In chat: `/rewind N|green [hard]`, `/undo`, `/fork N DIR`, `/check`, `/log`, `/continue`, `/verify`.

Checks: `--check CMD` (default: detected from Cargo.toml, go.mod, package.json, pytest, Makefile),
`--check-every N` (also mid-turn after N file-changing calls), `--rollback-after N` (restore the best
checked state after N consecutive worse results). `rune check` runs it by hand; `rune rewind --green`
targets the last passing check.

| Piece | How |
|---|---|
| Conversation = fold | Messages are rebuilt from the effective chain on every step. A `world.rewind` jumps to its target and appends a note, so history stays append-only (prompt cache and thinking signatures stay valid). There is no separate message store. |
| Exact data | The rendered request bytes of every model call are stored (content-addressed). `rune verify` re-renders them from the record; a mismatch means the record no longer explains what the model saw. The system prompt and tool schemas are stored once at spawn and reused byte for byte. |
| Tools | Read, Write, Edit, Bash, Grep, Glob (the shapes current models are trained on), plus Rewind. |
| Read-before-write | Every Read and Write pins the content hash the agent saw. Edit/Write refuse a file not read, or changed since. Rebuilt from the record on resume. |
| Self-rewind | `Rewind{point, lesson ≤300 chars, evidence}` restores conversation and files (keep-human) to the start of the current request or before a given call, then continues with only the lesson (plus the request, repeated). Max 3 per request; never past an outside-world action without a human. |
| Dry world | `--mode dry`: known outside-world actions (push, deploy, HTTP writes, MCP writes) are blocked; commands rune cannot classify run in an unprivileged user+network namespace, so they change the workspace but cannot reach outside. `--mode ask` asks; `--mode auto` runs everything. |
| Bash | Own process group, output to a file (background children don't block), timeout kills the group, head+tail clipping. |
| Checks | At stable points (turn end, optionally every N changing calls) the recorded world is built and tested in a long-lived per-worktree workspace moved by changed files only, so build caches stay warm; offline when possible. Results keyed by (tree, cmd): a world is never checked twice. Scores parsed from cargo, pytest, jest and go output, or `rune-score: N`. Failures and recoveries reach the model as harness notes. |
| Auto-rollback | After N consecutive checks worse than the best, a keep-human rewind to the best checked state, with the undone attempts listed for the model. At most 3 per request; never past an outside-world action. Abandoned branches stay in the record, and every recorded tree is pinned with a ref so git gc cannot collect them. |
| Model | Anthropic Messages API, or any OpenAI-compatible chat/completions gateway (`--api openai --base-url …`, `rune models`). The record keeps one block format; each session renders its requests for its API deterministically, so `rune verify` holds for both. SSE streaming accumulated into the non-streaming shape (tool-call fragments, usage incl. cached tokens), retries on 429/5xx/529 and stream errors. `--model`, `--effort`, `--show-thinking`. |

See [TESTING.md](TESTING.md) for how to try it with a real model, [docs/TODO.md](docs/TODO.md) for what is next ([docs/DEV-PLAN.md](docs/DEV-PLAN.md) and [docs/TEST-PLAN.md](docs/TEST-PLAN.md) for the long versions), and [docs/versioned-worlds.md](docs/versioned-worlds.md) for the original idea document, and [docs/results.md](docs/results.md) for results from real-model runs.

## Branch search (experimental)

```sh
rune search --hyp "fix the arithmetic" --hyp "check whether the test is wrong" --hyp "rewrite it" \
  --check "pytest -q" --hidden ../heldout --hidden-cmd "pytest -q heldout_test.py" "add() is wrong; fix it"
```

N attempts run in parallel from the current state, one per hypothesis (diversity is forced at the branch
point), each in its own overlayfs fork and on its own branch of the record. Each is scored by the visible
check and by held-out tests that are stacked over the attempt's layer only at evaluation time, so an attempt
can neither read nor overwrite them. The best attempt (passes held-out, then highest scores, then smallest
diff) is merged into the live worktree keep-human, and the session continues from its conversation. The
others stay as `search/<id>/<i>` branches with their worlds pinned. Forks show the main worktree's path to
the agent, and each Bash command in a fork runs in its own mount namespace with the fork bind-mounted over
that path, so even indirect paths land in the fork; the winner's conversation stays valid after the fork
directory is removed.

With unprivileged user namespaces (`unshare`, overlayfs with `userxattr`) the CLI re-executes itself inside
one and forks are overlays. Without them, forks are plain directory copies: same selection and merge, but
slower on big trees (≈0.6 s per attempt for 20k files) and shell commands only get literal path mapping. `--script DIR` runs scripted attempts (`attempt-<i>.json`) instead of a model.

Measured (2-core VM, 20k-file tree, 10 steps per attempt): layered snapshots equal a full scan (tested,
including deletions, replaced directories, ignored files, modes and symlinks); a fork mounts in 2–40 ms;
and since objects, trees, diffs and ignore rules are handled in-process, a layered event spawns no git
process: 26 ms per step vs 101 ms on the scan world with one attempt, 88 ms per step with 16 attempts on
2 cores (≈160 steps/s in aggregate once the base exists). Materializing the base tree (0.6–5 s for 20k files)
now dominates a search's start.

## Measurement (`rune eval`)

```sh
rune eval mine . --out eval/tasks --validate --max-steps 20  # smallest changes first; reject build failures
rune eval run eval/tasks --modes plain,checks,rollback,search --runs 3 --jobs 2 --out eval/out
rune eval report eval/out                      # report.md + report.json from the per-cell results
```

Mining records changed files, hunks and code lines in each task's `change` object and orders by files,
then hunks, then code lines. `--validate` accepts only tests that compile and fail at the base, and pass
at the source commit. Each side runs three times by default (`--validation-runs N`); inconsistent
results are rejected and every repetition is saved. A reference that only passes by luck is not a
sound task. New-API compile failures, collection errors, timeouts and missing tools are
rejected, rather than counted as regressions. Per-candidate reasons and compiler/test diagnostics go to
`eval/tasks.validation.json` (beside the task directory). Rejected candidates are removed if they were
previously written to that directory. Interface signatures are not inferred or added to the prompt.
`--max-steps` sets the budget written by the miner; edit `max_steps` in an individual task JSON for a
different budget on that task. Older task JSON files retain the default of 40 calls.
Cargo artifacts are isolated per workspace under `CARGO_TARGET_DIR/rune-workspaces/` when a cache root
is configured. This includes model Bash commands, automatic checks and final scoring: a shared target
for different historical sources can silently run the wrong test binary. Validation and discarded
fork/scoring caches are cleaned after use; check results from the older shared-target policy are ignored.

A task is a starting tree (a repo at a commit, or a directory), a prompt, an optional visible check, and
hidden tests (inline files, a directory, or paths from a commit) laid over the final tree only to score it.
The miner starts each task at the commit's parent, uses the commit message as the prompt, and runs exactly
the commit's test files (`cargo test --offline -p … --test …`, pytest paths, …). Each (task, mode, run) cell
runs in its own copy; results are written per cell, so a run resumes where it stopped. Search mode selects
by the visible check only: the hidden tests never steer, they only score. Keep the validation report
with the results so rejected candidates remain auditable.

## Versioned world

```
crates/runestone   engine (library): store, world, attribution, rewind, fork/bisect, classifier, hooks
crates/rune        CLI
```


| Piece | How |
|---|---|
| Event DAG | SQLite, id = sha256(parents, kind, ts, body), branch heads moved by compare-and-swap. Same schema for Postgres. `rune verify` recomputes every id. |
| World snapshots | Shadow bare git per worktree (`$RUNE_HOME/repos/<key>`), mode 700, strict default excludes (`.env*`, keys, `*.db`, `node_modules/`, `target/` …). Real `.git` never touched. |
| Attribution | From lifecycle position: `tool.pre→tool.post` = agent (that call), `turn.end→turn.start` = outside, anything else = unknown. |
| Outside-changes note | At `turn.start`: paths and counts only, never content. |
| Keep-human rewind | Rebase in plumbing: start at the target's tree, cherry-pick every non-agent segment after it (incl. unrecorded live edits) with `git merge-tree`, skip the agent's. Conflicts = human hunks that depended on agent work → parked as patches, never merged. Refuses to cross external actions without `--accept-external`, refuses if the worktree moved since the plan. Undo = restore the pre-rewind tree. |
| Hard rewind | Back to the target tree exactly. |
| Fork | Materialize any event's world into a new dir as a new branch sharing history (objects via git alternates). |
| Turn bisect | Binary search over distinct recorded worlds for the first where a command fails. Results cached by (tree, cmd). |
| Classifier | Two axes: state (read / local / local-outside / compensable / unknown / irreversible) × disclosure (none / internal / external). Static rules on parsed shell (compound, `$(…)`, redirects) and MCP op names. Unknown fails safe. |
| Hooks | `rune hook` ingests Claude Code and Kiro hook JSON. Fails open (writes a `gap` event). `RUNE_DRY_WORLD=1` blocks compensable/irreversible/unknown at pre-tool (exit 2). |
| Bench | `rune bench` → cold and warm p50/p95 snapshot latency. 20k files: ~360 ms cold, ~25–40 ms warm. |

## World commands

```sh
cargo build --release
rune install claude          # prints hook config to merge into .claude/settings.json
rune install kiro            # same for a Kiro agent config

rune log                     # events on the latest branch of this worktree
rune blame src/x.go          # per-path: turn, event, +/-, author, tool, call summary
rune changes                 # unrecorded changes since the last event
rune rewind --turn 14        # plan only
rune rewind --turn 14 --apply [--accept-external]
rune rewind --undo
rune fork --turn 14 ../try-a --name try-a
rune bisect --cmd 'cargo test -q'
rune classify -- 'cd a && make && git push'
rune bench
```

Without hooks you can drive it by hand: `rune record turn.start|tool.pre|tool.post|turn.end|manual`.

## Automatic check comparison

Automatic check comparison orders acceptance before partial progress: an exit-zero
(green) result always outranks a failing (red) result, even if the red result reports
more passing tests or a larger `rune-score:`. Within the same acceptance status,
higher progress wins: finite `rune-score: N` when supplied, otherwise the parsed
passing-test count, otherwise 1 for green / 0 for red. Equal scores keep the latest
checked state; only strictly worse consecutive checks count toward automatic
rollback. Initially red tasks can therefore retain partial improvements. Passing-test
counts are only a heuristic for a stable suite, not proof of quality when tests change.
Fresh and cached checks use the same comparison policy.

Automatic rollback candidates belong to the current user request only. Rune checks
that request's current world before the first model call, so even its first edit can
return to that baseline without undoing an earlier request's agent work. Check
compatibility requires the exact command, timeout, and comparison-policy version.
Changing any of these starts a new contiguous comparison period from the current
world, including on resume; switching back does not revive earlier candidates.
Older checks without this metadata are not automatic targets. Check cadence and
rollback threshold control when checks/restoration happen, not score compatibility.
Explicit historical rewind remains available. Automatic recovery still uses the
keep-human merge, refuses to cross recorded external actions, and is limited to
three rollbacks per request.

## Known limits

- Snapshots scan (`add -A`). Overlay write-capture slots in behind `World::snapshot()`.
- A conflicted file parks the whole segment's patch for that file, independent hunks included. Per-hunk split next.
- No mechanical-change detection, cgroups/fanotify, mtime handling beyond "restored files are written now".
- Excluded paths are never restored and not yet reported as "changed but excluded".
- No daemon/JSON-RPC yet; the library API is the API.
- No compaction yet (1M context); record-built compaction is next.
- Ctrl-C interrupts a turn; a model call still waiting for its first byte only notices at the next stream
  line (press Ctrl-C again to quit; resume closes dangling calls).
- In search forks, Bash runs in a mount namespace with the fork mounted over the main worktree path, and
  Write/Edit refuse paths whose real target (after symlinks) leaves the fork. Read still follows links.
- Per-event cost is dominated by git subprocesses; next step is in-process object and tree writing.

## Tests

`cargo test`: agent loop with a scripted model (exact re-render, append-only history, read guard,
self-rewind, dry world, offline sandbox, human rewind + continue), the HTTP/SSE provider against a mock
server (retry, thinking + signature, tool input JSON), and attribution, keep-human rewind, dependent-hunk parking, hard rewind + external guard,
plan/apply race, fork, bisect with cache, id verification, the classifier table and hook ingestion.
