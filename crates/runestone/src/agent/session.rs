//! The agent loop, built on the record. Each step folds the effective chain into messages, renders the
//! exact request, stores its bytes, calls the model and records the response; each tool call is recorded
//! with world snapshots before and after. Resume is re-reading: fold the chain and continue.

use super::fold::{current_task, effective_chain, fold, spawn_config};
use super::model::{Delta, Provider};
use super::{prompt, tools};
use crate::classify::{self, Class, State};
use crate::engine::Engine;
use crate::hook::{shrink, summary};
use crate::rewind::{self, Mode};
use crate::store::{Event, Store};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct Config {
    /// "anthropic" (Messages API) or "openai" (chat/completions). Fixed for the life of a session.
    pub api: String,
    pub model: String,
    pub max_tokens: u64,
    pub effort: Option<String>,
    /// "summarized" to see thinking; None leaves the model's default (omitted on current models).
    pub thinking_display: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config { api: "anthropic".into(), model: "claude-opus-5-5".into(), max_tokens: 32_000, effort: None, thinking_display: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// Run everything.
    Auto,
    /// Block compensable, irreversible and unknown actions.
    Dry,
    /// Ask the human for those.
    Ask,
}

#[allow(unused_variables)]
pub trait Ui {
    fn text(&mut self, t: &str) {}
    fn thinking(&mut self, t: &str) {}
    fn tool(&mut self, name: &str, summary: &str, class: &Class) {}
    fn tool_done(&mut self, text: &str, is_error: bool) {}
    fn note(&mut self, t: &str) {}
    fn retry(&mut self, t: &str) {}
    fn usage(&mut self, usage: &Value) {}
    fn check(&mut self, result: &crate::checks::CheckResult) {}
    fn ask(&mut self, question: &str) -> bool {
        false
    }
}

pub struct Quiet;
impl Ui for Quiet {}

pub struct TurnResult {
    pub text: String,
    pub steps: usize,
    pub stop: String,
    pub usage: Usage,
}

/// Token totals for one turn, summed over its model calls.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

impl Usage {
    fn add(&mut self, u: &Value) {
        self.input += u["input_tokens"].as_u64().unwrap_or(0);
        self.cache_read += u["cache_read_input_tokens"].as_u64().unwrap_or(0);
        self.cache_write += u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        self.output += u["output_tokens"].as_u64().unwrap_or(0);
    }
    /// Share of prompt tokens served from the cache.
    pub fn cache_hit(&self) -> f64 {
        let total = self.input + self.cache_read + self.cache_write;
        if total == 0 { 0.0 } else { self.cache_read as f64 / total as f64 }
    }
}

pub struct Session<'a> {
    pub eng: &'a Engine,
    pub branch: String,
    pub provider: Box<dyn Provider + 'a>,
    pub ui: Box<dyn Ui + 'a>,
    pub perm: Permission,
    pub max_steps: usize,
    pub checks: Option<Checks>,
}

/// Automatic checks at stable points: the end of every turn that changed files, and mid-turn after
/// `every` file-changing tool calls (0 = only at turn end).
#[derive(Debug, Clone)]
pub struct Checks {
    pub cmd: String,
    pub every: usize,
    /// Restore the best checked state after this many consecutive worse results (0 = never).
    pub rollback_after: usize,
    pub timeout: std::time::Duration,
}

const MAX_ROLLBACKS: usize = 3;

/// The API a branch's session speaks ("anthropic" when the spawn predates the setting).
pub fn api_of(store: &Store, branch: &str) -> Result<String> {
    let Some(h) = store.head(branch)? else { return Ok("anthropic".into()) };
    let chain = effective_chain(store, &h)?;
    Ok(spawn_config(&chain).and_then(|s| s.body["config"]["api"].as_str().map(String::from)).unwrap_or_else(|| "anthropic".into()))
}

/// Render the exact request for the conversation at the end of `chain` (a full fold; the reference that
/// `verify_requests` checks the incremental path against).
pub fn render(store: &Store, chain: &[Event]) -> Result<Vec<u8>> {
    let spawn = spawn_config(chain).context("this branch has no rune session; start one with `rune chat`")?;
    let folded = fold(store, chain)?;
    render_messages(store, spawn, &folded.messages)
}

impl Engine {
    /// Render the next request for `branch` from the cached fold, folding only events added since the
    /// last call. A rewind on the way (or a cold cache) falls back to a full fold. Returns the request
    /// bytes and the read-before-write pins.
    pub fn render_head(&self, branch: &str) -> Result<(Vec<u8>, std::collections::HashMap<String, String>)> {
        use super::fold::Folder;
        let head = self.store.head(branch)?.with_context(|| format!("no branch {branch}"))?;
        let mut cache = self.fold_cache.borrow_mut();
        let mut fresh = None;
        if let Some(f) = cache.get_mut(branch) {
            if f.last.as_deref() != Some(head.as_str()) {
                let mut new = Vec::new();
                let mut cur = Some(head.clone());
                let mut reached = false;
                while let Some(id) = cur {
                    if f.last.as_deref() == Some(id.as_str()) {
                        reached = true;
                        break;
                    }
                    let ev = self.store.get(&id)?;
                    if ev.kind == "world.rewind" || new.len() > 10_000 {
                        break; // the effective chain jumps here: refold from scratch
                    }
                    cur = ev.parents.first().cloned();
                    new.push(ev);
                }
                if reached {
                    for ev in new.iter().rev() {
                        f.push(&self.store, ev)?;
                    }
                } else {
                    fresh = Some(());
                }
            }
        } else {
            fresh = Some(());
        }
        if fresh.is_some() {
            let mut f = Folder::default();
            for ev in effective_chain(&self.store, &head)? {
                f.push(&self.store, &ev)?;
            }
            cache.insert(branch.to_string(), f);
        }
        let f = cache.get(branch).expect("cached fold");
        let spawn = f.spawn.as_ref().context("this branch has no rune session; start one with `rune chat`")?;
        Ok((render_messages(&self.store, spawn, f.messages())?, f.seen().clone()))
    }
}

fn render_messages(store: &Store, spawn: &Event, messages: &[Value]) -> Result<Vec<u8>> {
    let cfg = &spawn.body["config"];
    let system = String::from_utf8(store.blob(spawn.str("system").unwrap_or_default())?)?;
    let tools: Value = serde_json::from_slice(&store.blob(spawn.str("tools").unwrap_or_default())?)?;
    if cfg["api"].as_str() == Some("openai") {
        return Ok(serde_json::to_vec(&super::openai::render(cfg, &system, &tools, messages))?);
    }
    let mut body = json!({
        "model": cfg["model"],
        "max_tokens": cfg["max_tokens"],
        "stream": true,
        "system": [{ "type": "text", "text": system }],
        "tools": tools,
        "messages": messages,
        "cache_control": { "type": "ephemeral" },
    });
    if let Some(d) = cfg["thinking_display"].as_str() {
        body["thinking"] = json!({ "type": "adaptive", "display": d });
    }
    if let Some(e) = cfg["effort"].as_str() {
        body["output_config"] = json!({ "effort": e });
    }
    Ok(serde_json::to_vec(&body)?)
}

/// Re-render every recorded request from the record and compare with the stored bytes. A mismatch means
/// the fold or renderer drifted: the record no longer explains what the model saw.
pub fn verify_requests(eng: &Engine, branch: &str) -> Result<Vec<(String, bool)>> {
    let mut out = Vec::new();
    for ev in eng.lineage(branch)? {
        if ev.kind != "model.call" {
            continue;
        }
        let Some(parent) = ev.parents.first() else { continue };
        let chain = effective_chain(&eng.store, parent)?;
        let rendered = render(&eng.store, &chain)?;
        let stored = eng.store.blob(ev.str("request").unwrap_or_default())?;
        out.push((ev.short().to_string(), rendered == stored));
    }
    Ok(out)
}

/// Acceptance and world restoration are independent outcomes of a check.
struct CheckOutcome {
    green: bool,
    rolled_back: bool,
}

impl<'a> Session<'a> {
    /// Start a session on an empty branch: the system prompt, tool definitions and config are stored once.
    pub fn spawn(eng: &Engine, branch: &str, cfg: &Config, date: &str) -> Result<Event> {
        if let Some(h) = eng.store.head(branch)? {
            let chain = effective_chain(&eng.store, &h)?;
            if spawn_config(&chain).is_some() {
                bail!("branch {branch} already has a session");
            }
        }
        let system = eng.store.put_blob(prompt::system(&eng.world.worktree, date).as_bytes())?;
        let tools = eng.store.put_blob(&serde_json::to_vec(&tools::definitions())?)?;
        eng.record(
            branch,
            "spawn",
            json!({
                "harness": "rune",
                "system": system,
                "tools": tools,
                "config": { "api": cfg.api, "model": cfg.model, "max_tokens": cfg.max_tokens, "effort": cfg.effort, "thinking_display": cfg.thinking_display },
            }),
        )
    }

    pub fn chain(&self) -> Result<Vec<Event>> {
        let head = self.eng.store.head(&self.branch)?.with_context(|| format!("no branch {}", self.branch))?;
        effective_chain(&self.eng.store, &head)
    }

    pub fn turn(&mut self, prompt: &str) -> Result<TurnResult> {
        self.turn_with(prompt, None)
    }

    /// A turn whose user message is preceded by a harness note (e.g. the approach a search branch takes).
    pub fn turn_with(&mut self, prompt: &str, note: Option<&str>) -> Result<TurnResult> {
        let mut body = json!({ "harness": "rune", "prompt": prompt });
        if let Some(n) = note {
            body["note"] = json!(n);
        }
        let ev = self.eng.record(&self.branch, "turn.start", body)?;
        if let Some(n) = ev.str("note") {
            self.ui.note(n);
        }
        self.run_loop()
    }

    /// Continue from the current head (after a crash, or after a rewind the human applied).
    pub fn run_loop(&mut self) -> Result<TurnResult> {
        let tmp = self.eng.home.join("tmp");
        self.eng.cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        let _cancel = super::cancel::install(self.eng.cancel.clone());
        // Each request and each contiguous check policy starts from its own current world.
        // Old records without policy metadata are deliberately not rollback candidates.
        let chain = self.chain()?;
        if self.checks.is_some() && current_task(&chain).is_some() && self.current_check(&chain).is_none() {
            self.run_check()?;
        }
        let mut since_check = 0usize; // file-changing calls since the last check
        // Reconstruct pending edits on resume, rather than forgetting an interrupted check.
        let mut dirty = if self.checks.is_some() {
            let chain = self.chain()?;
            let tree = self.eng.world.snapshot()?;
            self.current_check(&chain).and_then(Event::tree) != Some(tree.as_str())
        } else { false };
        let mut usage = Usage::default();
        for step in 1..=self.max_steps {
            let (req, seen) = self.eng.render_head(&self.branch)?;
            let req_hash = self.eng.store.put_blob(&req)?;
            let ui = &mut self.ui;
            let resp = self.provider.send(&req, &mut |d| match d {
                Delta::Text(t) => ui.text(t),
                Delta::Thinking(t) => ui.thinking(t),
                Delta::Retry(t) => ui.retry(t),
                Delta::ToolUse(_) => {}
            });
            let resp = match resp {
                Ok(r) => r,
                Err(e) if super::cancel::is_interrupted(&e) => {
                    self.eng.record(&self.branch, "model.error", json!({ "request": req_hash, "error": "interrupted by the user" }))?;
                    self.eng.record(&self.branch, "turn.end", json!({ "stop": "interrupted" }))?;
                    return Ok(TurnResult { text: String::new(), steps: step, stop: "interrupted".into(), usage });
                }
                Err(e) => {
                    self.eng.record(&self.branch, "model.error", json!({ "request": req_hash, "error": format!("{e:#}") }))?;
                    return Err(e);
                }
            };
            self.ui.usage(&resp["usage"]);
            usage.add(&resp["usage"]);
            let mut content = resp["content"].clone();
            unique_ids(&mut content, &req, &req_hash);
            let text: String = content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let stop = resp["stop_reason"].as_str().unwrap_or("").to_string();
            self.eng.record(
                &self.branch,
                "model.call",
                json!({
                    "request": req_hash,
                    "response": { "id": resp["id"], "model": resp["model"], "content": content, "stop_reason": stop, "usage": resp["usage"] },
                    "summary": text.chars().take(120).collect::<String>(),
                }),
            )?;
            let uses: Vec<Value> = content.as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use").cloned().collect();
            if stop == "pause_turn" {
                continue;
            }
            if uses.is_empty() {
                if dirty && self.checks.is_some() {
                    dirty = false;
                    since_check = 0;
                    let outcome = self.run_check_outcome()?;
                    if !outcome.green || outcome.rolled_back {
                        continue; // failed-check feedback or the restored world needs another step
                    }
                }
                if self.checks.is_some() && self.current_check(&self.chain()?)
                    .is_some_and(|e| e.body["score"]["green"] == false)
                {
                    continue; // final check feedback is in the next exact rendered request
                }
                self.eng.record(&self.branch, "turn.end", json!({ "stop": stop }))?;
                return Ok(TurnResult { text, steps: step, stop, usage });
            }
            let mut ctx = tools::Ctx { worktree: self.eng.world.worktree.clone(), tmp: tmp.clone(), seen, offline: false, alias: self.eng.world.alias.clone() };
            for tu in uses {
                let (id, name, input) = (tu["id"].as_str().unwrap_or(""), tu["name"].as_str().unwrap_or(""), &tu["input"]);
                if super::cancel::is_set() {
                    // Every tool_use still gets a result, so the conversation stays valid for the next turn.
                    self.eng.record(
                        &self.branch,
                        "tool.post",
                        json!({ "call": id, "tool": name, "summary": "not run", "result": "Not run: the user interrupted the turn.", "is_error": true }),
                    )?;
                    continue;
                }
                if name == "Rewind" {
                    match self.self_rewind(id, input)? {
                        None => break, // rewound: everything after the point, including the rest of this message, is gone
                        Some(reason) => {
                            self.ui.tool(name, &reason, &Class { state: State::Read, disclosure: classify::Disclosure::None, reason: String::new() });
                            self.ui.tool_done(&reason, true);
                            self.eng.record(&self.branch, "tool.post", json!({ "call": id, "tool": name, "summary": "rejected", "result": reason, "is_error": true }))?;
                            continue;
                        }
                    }
                }
                if self.call_tool(&mut ctx, id, name, input)? {
                    since_check += 1;
                    dirty = true;
                }
            }
            if super::cancel::is_set() {
                self.eng.record(&self.branch, "turn.end", json!({ "stop": "interrupted" }))?;
                return Ok(TurnResult { text, steps: step, stop: "interrupted".into(), usage });
            }
            let every = self.checks.as_ref().map(|c| c.every).unwrap_or(0);
            if every > 0 && since_check >= every {
                since_check = 0;
                dirty = false;
                self.run_check()?;
            }
        }
        // The step limit is a stable boundary too. Do not leave the last edits unchecked just
        // because they did not reach check_every, and allow rollback without buying another call.
        if dirty && self.checks.is_some() {
            self.run_check()?;
        }
        self.eng.record(&self.branch, "turn.end", json!({ "stop": "max_steps" }))?;
        Ok(TurnResult { text: format!("Stopped after {} steps.", self.max_steps), steps: self.max_steps, stop: "max_steps".into(), usage })
    }

    /// Run one tool call. Returns whether it changed files.
    fn call_tool(&mut self, ctx: &mut tools::Ctx, id: &str, name: &str, input: &Value) -> Result<bool> {
        let sum = summary(name, input);
        let mut class = classify::tool(name, input);
        let mut outside = false;
        if matches!(name, "Write" | "Edit") {
            if let Some(p) = input["file_path"].as_str() {
                if !ctx.inside(&ctx.resolve(p)) {
                    outside = true;
                    class = Class { state: State::LocalOutside, disclosure: class.disclosure, reason: format!("{name} outside the worktree") };
                }
            }
        }
        // A write that lands outside the worktree (directly or through a symlink) is not recorded, so no
        // rewind can undo it. A fork never may; a dry session may not; ask mode asks.
        let refused = if !outside {
            None
        } else if ctx.alias.is_some() {
            Some("This is a fork: writes outside it are refused (the path, or a symlink on it, leads out).".to_string())
        } else {
            match self.perm {
                Permission::Auto => None,
                Permission::Dry => Some("Blocked: the path, or a symlink on it, leads outside the worktree, where rune cannot rewind it. Write inside the worktree.".into()),
                Permission::Ask => {
                    if self.ui.ask(&format!("Allow {name} `{sum}`? It lands outside the worktree; rune cannot rewind it.")) {
                        None
                    } else {
                        Some(format!("The user declined `{sum}`. Do not retry it; continue without it or ask the user."))
                    }
                }
            }
        };
        if input.get("__unparsed").is_some() {
            let msg = "The tool input was not valid JSON (the response may have hit max_tokens). Retry with a smaller call.";
            self.eng.record(&self.branch, "tool.post", json!({ "call": id, "tool": name, "summary": sum, "result": msg, "is_error": true }))?;
            return Ok(false);
        }
        // Dry world: known outside-world actions are blocked; commands we cannot classify run with no
        // network, so they can change the workspace but cannot reach anything outside it.
        let mut offline = false;
        let blocked = if refused.is_some() {
            refused
        } else if class.gated() {
            match self.perm {
                Permission::Auto => None,
                Permission::Dry if class.state == State::Unknown && name == "Bash" && tools::offline_available() => {
                    offline = true;
                    None
                }
                Permission::Dry => Some(format!(
                    "Blocked: `{sum}` is {:?} ({}). Actions that reach outside the local workspace are disabled in this session. Continue without it, and tell the user what you would have run.",
                    class.state, class.reason
                )),
                Permission::Ask => {
                    let q = format!("Allow {name} `{sum}`? ({:?}/{:?}: {})", class.state, class.disclosure, class.reason);
                    if self.ui.ask(&q) {
                        None
                    } else {
                        Some(format!("The user declined `{sum}`. Do not retry it; continue without it or ask the user."))
                    }
                }
            }
        } else if self.perm == Permission::Dry && name == "Bash" && class.disclosure == classify::Disclosure::External {
            // e.g. curl GET, npm install: local by state, but data would leave. Offline if we can, else block.
            if tools::offline_available() {
                offline = true;
                None
            } else {
                Some(format!("Blocked: `{sum}` would send data outside ({}). Network access is disabled in this session.", class.reason))
            }
        } else {
            None
        };
        self.ui.tool(name, &sum, &class);
        if let Some(msg) = blocked {
            self.ui.tool_done(&msg, true);
            self.eng.record(
                &self.branch,
                "tool.blocked",
                json!({ "call": id, "tool": name, "summary": sum, "class": class, "result": msg, "is_error": true }),
            )?;
            return Ok(false);
        }
        let mut pre = json!({ "call": id, "tool": name, "summary": sum, "input": shrink(input), "class": class });
        if offline {
            pre["sandbox"] = json!("offline");
        }
        self.eng.record(&self.branch, "tool.pre", pre)?;
        ctx.offline = offline;
        let out = ctx.run(name, input);
        ctx.offline = false;
        for (k, v) in &out.seen {
            ctx.seen.insert(k.clone(), v.clone());
        }
        self.ui.tool_done(&out.text, out.is_error);
        let mut body = json!({ "call": id, "tool": name, "summary": sum, "is_error": out.is_error, "exit": out.exit, "seen": out.seen });
        if out.text.len() > 16_384 {
            body["result_blob"] = json!(self.eng.store.put_blob(out.text.as_bytes())?);
        } else {
            body["result"] = json!(out.text);
        }
        let post = self.eng.record(&self.branch, "tool.post", body)?;
        Ok(!crate::engine::changes(&post).is_empty())
    }

    fn check_policy(&self) -> Value {
        match &self.checks {
            Some(c) => json!({ "cmd": c.cmd, "timeout_ms": c.timeout.as_millis(), "comparison": "acceptance-progress-v1" }),
            None => Value::Null,
        }
    }

    fn compatible_check(&self, e: &Event, task: &str) -> bool {
        e.kind == "check" && e.str("task") == Some(task) && e.body["policy"] == self.check_policy()
    }

    fn current_check<'b>(&self, chain: &'b [Event]) -> Option<&'b Event> {
        let (_, task) = current_task(chain)?;
        chain.iter().rev().find(|e| e.kind == "check").filter(|e| self.compatible_check(e, &task))
    }

    /// Check the current world and record the result. Returns true when it triggered a rollback.
    pub fn run_check(&mut self) -> Result<bool> {
        Ok(self.run_check_outcome()?.rolled_back)
    }

    fn run_check_outcome(&mut self) -> Result<CheckOutcome> {
        let Some(cfg) = self.checks.clone() else { return Ok(CheckOutcome { green: true, rolled_back: false }) };
        let chain = self.chain()?;
        let tree = self.eng.world.snapshot()?;
        let res = crate::checks::run(self.eng, &tree, &cfg.cmd, cfg.timeout)?;
        let prev = self.current_check(&chain);
        let prev_value = prev.and_then(|p| p.body["score"]["value"].as_f64());
        let prev_green = prev.and_then(|p| p.body["score"]["green"].as_bool());
        let sc = &res.score;
        let counts = if sc.passed + sc.failed > 0 { format!("{} passed, {} failed", sc.passed, sc.failed) } else { format!("exit {}", res.exit) };
        let note = if !sc.green {
            let last: Vec<&str> = res.tail.lines().collect();
            let last = last[last.len().saturating_sub(15)..].join("\n");
            Some(format!("[harness event, not from the user] Automatic check `{}` on the current files: failing ({counts}). Last lines:\n{last}", cfg.cmd))
        } else if prev_green == Some(false) {
            Some(format!("[harness event, not from the user] Automatic check `{}` passes again ({counts}).", cfg.cmd))
        } else if prev_value.is_some_and(|v| sc.value < v) {
            Some(format!("[harness event, not from the user] Automatic check `{}` passes, but the score dropped from {} to {} ({counts}).", cfg.cmd, prev_value.unwrap_or(0.0), sc.value))
        } else {
            None
        };
        let mut body = json!({
            "cmd": cfg.cmd, "exit": res.exit, "score": sc, "cached": res.cached,
            "task": current_task(&chain).map(|(_, task)| task), "policy": self.check_policy(),
            "duration_ms": res.duration_ms, "output": res.tail,
        });
        if let Some(n) = &note {
            body["note"] = json!(n);
        }
        self.eng.record_tree(&self.branch, "check", &tree, body)?;
        self.ui.check(&res);
        let rolled_back = cfg.rollback_after > 0 && self.maybe_rollback(cfg.rollback_after)?;
        Ok(CheckOutcome { green: sc.green, rolled_back })
    }

    /// Restore the best checked state when the last `n` checks were all worse than it.
    fn maybe_rollback(&mut self, n: usize) -> Result<bool> {
        let chain = self.chain()?;
        let Some((_, task)) = current_task(&chain) else { return Ok(false) };
        let mut scores: Vec<(usize, crate::checks::Score)> = chain
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, e)| e.kind == "check")
            .take_while(|(_, e)| self.compatible_check(e, &task))
            .filter_map(|(i, e)| serde_json::from_value(e.body["score"].clone()).ok().map(|score| (i, score)))
            .collect();
        scores.reverse();
        // Acceptance outranks progress; on ties keep the latest state.
        let Some((best_idx, best)) = scores.iter().fold(None, |acc: Option<&(usize, crate::checks::Score)>, x| match acc {
            Some(a) if a.1.compare(&x.1).is_gt() => Some(a),
            _ => Some(x),
        }) else {
            return Ok(false);
        };
        let streak = scores.iter().rev().take_while(|(_, v)| v.compare(best).is_lt()).count();
        if streak < n {
            return Ok(false);
        }
        let done = self
            .eng
            .lineage(&self.branch)?
            .iter()
            .filter(|e| e.kind == "world.rewind" && e.str("task") == Some(&task) && e.body.get("auto").is_some())
            .count();
        if done >= MAX_ROLLBACKS {
            return Ok(false);
        }
        let target = chain[*best_idx].clone();
        let plan = rewind::plan(self.eng, &self.branch, &target, Mode::KeepHuman)?;
        if !plan.external.is_empty() {
            self.ui.note("[rune] checks regressed, but rolling back would cross actions that reached the outside world; not rolling back.");
            return Ok(false);
        }
        let is_task_start = |e: &Event| (e.kind == "turn.start" && e.id == task) || (e.kind == "world.rewind" && e.str("task") == Some(&task));
        let has_prompt = chain[..=*best_idx].iter().any(|e| is_task_start(e));
        let prompt = if has_prompt { None } else { self.eng.store.get(&task)?.str("prompt").map(str::to_string) };
        let attempts: Vec<String> = plan
            .dropped
            .iter()
            .filter(|d| d.author == "agent")
            .map(|d| format!("{} [{}]", d.label, d.changed.join(", ")))
            .take(10)
            .collect();
        let best_desc = {
            let s = &target.body["score"];
            match (s["passed"].as_u64(), s["failed"].as_u64()) {
                (Some(p), Some(f)) if p + f > 0 => format!("{p} passed, {f} failed"),
                _ => format!("score {}", best.value),
            }
        };
        let rest = rewind::note(&plan, None, prompt.as_deref());
        let rest = rest.trim_start_matches("[harness event, not from the user] ");
        let note = format!(
            "[harness event, not from the user] Automatic checks got worse {streak} times in a row after the best result so far ({best_desc}). {rest}\nUndone attempts:\n- {}\nTry a different approach instead of repeating them.",
            if attempts.is_empty() { "(none recorded)".to_string() } else { attempts.join("\n- ") }
        );
        let cur_turn = chain.last().and_then(Event::turn).unwrap_or(0);
        let t_turn = target.turn().unwrap_or(0);
        let turn = if t_turn < cur_turn { t_turn + 1 } else { cur_turn };
        rewind::apply_with(
            self.eng,
            &plan,
            false,
            json!({ "note": note, "task": task, "turn": turn, "auto": true, "streak": streak, "best": target.id }),
        )?;
        self.ui.note(&note);
        Ok(true)
    }

    /// Returns None when the rewind happened, or Some(reason) when it was rejected.
    fn self_rewind(&mut self, call: &str, input: &Value) -> Result<Option<String>> {
        let chain = self.chain()?;
        let Some((_, task)) = current_task(&chain) else { return Ok(Some("There is no request to rewind within.".into())) };
        let lesson = input["lesson"].as_str().unwrap_or("").trim().to_string();
        let evidence = input["evidence"].as_str().unwrap_or("").trim().to_string();
        if lesson.is_empty() || evidence.is_empty() {
            return Ok(Some("Rewind needs both a lesson and the evidence behind it.".into()));
        }
        if lesson.chars().count() > 300 {
            return Ok(Some("The lesson is longer than 300 characters. Shorten it to what failed and what to do instead.".into()));
        }
        let done = self
            .eng
            .lineage(&self.branch)?
            .iter()
            .filter(|e| e.kind == "world.rewind" && e.str("task") == Some(&task) && e.body.get("lesson").is_some())
            .count();
        if done >= 3 {
            return Ok(Some("You have already rewound 3 times for this request. Continue, or tell the user what is blocking you.".into()));
        }
        let is_task_start = |e: &Event| (e.kind == "turn.start" && e.id == task) || (e.kind == "world.rewind" && e.str("task") == Some(&task));
        let target_idx = match input["point"].as_str().unwrap_or("request_start") {
            "before_call" => {
                let id = input["call_id"].as_str().unwrap_or("");
                let found = chain.iter().position(|e| {
                    e.kind == "model.call"
                        && e.body["response"]["content"].as_array().into_iter().flatten().any(|b| b["type"] == "tool_use" && b["id"] == id)
                });
                match found {
                    Some(i) if i > 0 => i - 1,
                    _ => return Ok(Some(format!("No earlier tool call with id {id:?} in this conversation."))),
                }
            }
            _ => match chain.iter().rposition(|e| is_task_start(e)) {
                Some(i) if chain[i].kind == "turn.start" => i - 1,
                Some(i) => i,
                None => return Ok(Some("Could not find the start of the current request.".into())),
            },
        };
        let target = chain[target_idx].clone();
        let plan = rewind::plan(self.eng, &self.branch, &target, Mode::KeepHuman)?;
        if !plan.external.is_empty() {
            let list: Vec<String> = plan.external.iter().map(|e| e.label.clone()).collect();
            let q = format!("The agent wants to rewind past actions that stay live outside: {}. Allow?", list.join("; "));
            if !(self.perm == Permission::Ask && self.ui.ask(&q)) {
                return Ok(Some(format!(
                    "Cannot rewind past actions that reached the outside world ({}). Pick a later point, or continue.",
                    list.join("; ")
                )));
            }
        }
        let has_prompt = chain[..=target_idx].iter().any(|e| is_task_start(e));
        let prompt = if has_prompt { None } else { self.eng.store.get(&task)?.str("prompt").map(str::to_string) };
        let cur_turn = chain.last().and_then(Event::turn).unwrap_or(0);
        let t_turn = target.turn().unwrap_or(0);
        let turn = if t_turn < cur_turn { t_turn + 1 } else { cur_turn };
        let note = rewind::note(&plan, Some((&lesson, &evidence)), prompt.as_deref());
        rewind::apply_with(
            self.eng,
            &plan,
            true,
            json!({ "note": note, "lesson": lesson, "evidence": evidence, "task": task, "turn": turn, "call": call, "self": true }),
        )?;
        self.ui.note(&note);
        Ok(None)
    }
}

/// Tool-call ids must be unique in the conversation, or results attach to the wrong call. Gateways that
/// omit ids (we name them call_0, call_1, …) or reuse them across turns break that, so rename any id that
/// is empty, repeated within the message, or already in the request. Deterministic: same request, same ids.
pub(crate) fn unique_ids(content: &mut Value, req: &[u8], req_hash: &str) {
    let mut used = std::collections::HashSet::new();
    for (i, b) in content.as_array_mut().into_iter().flatten().enumerate() {
        if b["type"] != "tool_use" {
            continue;
        }
        let id = b["id"].as_str().unwrap_or("").to_string();
        let quoted = format!("\"{id}\"");
        let clash = id.is_empty() || used.contains(&id) || req.windows(quoted.len()).any(|w| w == quoted.as_bytes());
        let id = if clash { format!("{}_{}_{i}", if id.is_empty() { "call" } else { &id }, &req_hash[..8]) } else { id };
        used.insert(id.clone());
        b["id"] = json!(id);
    }
}
