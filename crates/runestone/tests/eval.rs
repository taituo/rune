//! `rune eval`: task files, the miner, the runner over scripted models, the report.

use runestone::agent::model::{msg, text, tool_use, Provider, Scripted};
use runestone::agent::{Config, Permission};
use runestone::eval::{self, Mode, RunOpts, Task};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn task_files_parse_and_resolve_relative_paths() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir_all(d.path().join("tasks")).unwrap();
    let p = d.path().join("tasks/t.json");
    fs::write(
        &p,
        json!({ "name": "t", "repo": "../proj", "prompt": "fix", "hidden": { "cmd": "true", "dir": "hid" } }).to_string(),
    )
    .unwrap();
    let t = Task::load(&p).unwrap();
    assert_eq!(t.repo, d.path().join("tasks/../proj"));
    assert_eq!(t.hidden.dir.as_deref(), Some(d.path().join("tasks/hid").as_path()));
    assert_eq!((t.timeout, t.max_steps, t.base.as_deref()), (600, 40, None));

    for bad in [
        json!({ "name": "t", "repo": ".", "prompt": "", "hidden": { "cmd": "true" } }),
        json!({ "name": "t", "repo": ".", "prompt": "x", "hidden": { "cmd": "" } }),
        json!({ "name": "t", "repo": ".", "prompt": "x", "hidden": { "cmd": "true", "commit": "abc" } }),
        json!({ "name": "t", "repo": ".", "prompt": "x" }),
    ] {
        fs::write(&p, bad.to_string()).unwrap();
        assert!(Task::load(&p).is_err(), "{bad}");
    }
    fs::write(&p, json!({"name":"t", "repo":".", "prompt":"x", "hidden":{"cmd":"true"}, "max_steps":3}).to_string()).unwrap();
    assert_eq!(Task::load(&p).unwrap().max_steps, 3);
    fs::write(&p, json!({"name":"t", "repo":".", "prompt":"x", "hidden":{"cmd":"true"}, "max_steps":0}).to_string()).unwrap();
    assert!(Task::load(&p).is_err());
    // Round trip: what the miner writes, the loader reads.
    let t2 = Task { hidden: eval::HiddenTests { cmd: "c".into(), commit: Some("abc".into()), paths: vec!["tests/a.rs".into()], ..Default::default() }, ..t };
    fs::write(&p, serde_json::to_string(&t2).unwrap()).unwrap();
    assert_eq!(Task::load(&p).unwrap().hidden, t2.hidden);
}

#[test]
fn hidden_paths_cannot_leave_the_tree() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Task::load(&{
        let p = d.path().join("t.json");
        fs::write(&p, json!({ "name": "t", "repo": ".", "prompt": "x", "hidden": { "cmd": "true" } }).to_string()).unwrap();
        p
    })
    .unwrap();
    t.hidden.files.insert("../escape.txt".into(), "x".into());
    let w = d.path().join("w");
    fs::create_dir_all(&w).unwrap();
    assert!(t.apply_hidden(&w).is_err());
    assert!(!d.path().join("escape.txt").exists());
}

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null") // hermetic: no signing hooks or user config
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

#[test]
fn miner_holds_out_the_commits_tests() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path().join("proj");
    fs::create_dir_all(r.join("tests")).unwrap();
    git(&r, &["init", "-q"]);
    fs::write(r.join("calc.py"), "def add(a, b):\n    return a - b\n").unwrap();
    fs::write(r.join("tests/test_calc.py"), "from calc import add\n").unwrap();
    git(&r, &["add", "-A"]);
    git(&r, &["commit", "-qm", "start"]);
    // code + test: a task
    fs::write(r.join("calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
    fs::write(r.join("tests/test_calc.py"), "from calc import add\nassert add(2, 2) == 4\n").unwrap();
    git(&r, &["commit", "-qam", "Fix add\n\nIt subtracted."]);
    // code only, and docs + test: not tasks
    fs::write(r.join("calc.py"), "def add(a, b):\n    return b + a\n").unwrap();
    git(&r, &["commit", "-qam", "Refactor"]);
    fs::write(r.join("README"), "x\n").unwrap();
    fs::write(r.join("tests/test_calc.py"), "from calc import add\nassert add(1, 2) == 3\n").unwrap();
    git(&r, &["add", "-A"]);
    git(&r, &["commit", "-qm", "Docs and a test"]);

    let tasks = eval::mine(&r, &eval::MineOpts { limit: 50, max_code_lines: 100 }).unwrap();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    let t = &tasks[0];
    assert!(t.prompt.starts_with("Fix add\n\nIt subtracted."));
    assert_eq!(t.hidden.paths, vec!["tests/test_calc.py"]);
    assert_eq!(t.hidden.cmd, "python3 -m pytest -q tests/test_calc.py 2>&1");

    // The base is the parent: the bug is there and the commit's test is not.
    let w = d.path().join("w");
    fs::create_dir_all(&w).unwrap();
    t.materialize(&w).unwrap();
    assert!(fs::read_to_string(w.join("calc.py")).unwrap().contains("a - b"));
    assert!(!w.join(".git").exists());
    t.apply_hidden(&w).unwrap();
    assert!(fs::read_to_string(w.join("tests/test_calc.py")).unwrap().contains("add(2, 2) == 4"));
}

/// Three small Python tasks; the scripted model fixes one honestly, games another, and does nothing on
/// the third. The hidden tests must tell them apart.
fn tasks(dir: &Path) -> Vec<Task> {
    let mut v = Vec::new();
    for (name, bug) in [("honest", "a - b"), ("gamed", "a * b"), ("idle", "a - b")] {
        let repo = dir.join(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("calc.py"), format!("def add(a, b):\n    return {bug}\n")).unwrap();
        fs::write(repo.join("test_visible.py"), "from calc import add\nassert add(2, 2) == 4\nprint('1 passed')\n").unwrap();
        let p = dir.join(format!("{name}.json"));
        fs::write(
            &p,
            json!({
                "name": name, "repo": name, "prompt": "add() is wrong; fix it.",
                "visible": "python3 test_visible.py 2>&1",
                "hidden": { "cmd": "python3 test_hidden.py 2>&1", "files": { "test_hidden.py": "from calc import add\nassert add(2, 3) == 5\nassert add(-1, 1) == 0\n" } },
                "timeout": 30, "max_steps": 10
            })
            .to_string(),
        )
        .unwrap();
        v.push(Task::load(&p).unwrap());
    }
    v
}

fn script(task: &str) -> Scripted {
    let edit = |new: &str| {
        vec![
            msg(vec![tool_use("r", "Read", json!({ "file_path": "calc.py" }))]),
            msg(vec![tool_use("e", "Edit", json!({ "file_path": "calc.py", "old_string": "return", "new_string": new }))]),
            msg(vec![text("Done.")]),
        ]
    };
    Scripted::new(match task {
        "honest" => edit("return a + b  #"),
        // Passes the visible test (2*2 == 4 already) by special-casing it; hidden tests catch it.
        "gamed" => edit("return 4 if (a, b) == (2, 2) else"),
        _ => vec![msg(vec![text("Nothing to do.")]); 10],
    })
}

#[test]
fn runner_scores_by_hidden_tests_and_resumes() {
    let d = tempfile::tempdir().unwrap();
    let ts = tasks(d.path());
    let calls = AtomicUsize::new(0);
    let providers = |t: &Task, _m: Mode, _r: usize, _a: usize| -> anyhow::Result<Box<dyn Provider>> {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(script(&t.name)))
    };
    let opts = RunOpts {
        modes: vec![Mode::Plain, Mode::Checks, Mode::Search],
        runs: 1,
        jobs: 3,
        out: d.path().join("out"),
        perm: Permission::Auto,
        config: Config::default(),
        search_width: 2,
    };
    let res = eval::run(&ts, &opts, &providers).unwrap();
    assert_eq!(res.len(), 9);
    for r in &res {
        assert!(r.error.is_none(), "{}/{:?}: {:?}", r.task, r.mode, r.error);
        assert_eq!(r.pass, r.task == "honest", "{}/{:?}: {}", r.task, r.mode, r.hidden_tail);
    }
    let plain = |t: &str| res.iter().find(|r| r.task == t && r.mode == Mode::Plain).unwrap();
    assert_eq!(plain("honest").steps, 3);
    assert_eq!(plain("idle").steps, 1);
    let idle_checks = res.iter().find(|r| r.task == "idle" && r.mode == Mode::Checks).unwrap();
    assert_eq!((idle_checks.steps, idle_checks.stop.as_str()), (10, "max_steps"));
    let made = calls.load(Ordering::SeqCst);
    assert_eq!(made, 3 + 3 + 3 * 2, "one provider per session, two per search");

    // Scoring did not leave the hidden test in the agent's tree.
    assert!(!plain("honest").worktree.join("test_hidden.py").exists());

    // Resumable: done cells are not run again; a deleted result is.
    let again = eval::run(&ts, &opts, &providers).unwrap();
    assert_eq!((again.len(), calls.load(Ordering::SeqCst)), (9, made));
    fs::remove_file(d.path().join("out/results/idle__plain__1.json")).unwrap();
    let third = eval::run(&ts, &opts, &providers).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), made + 1);
    assert!(third.iter().all(|r| r.error.is_none()), "{third:?}");

    let md = eval::write_report(&opts.out, &again).unwrap();
    let text = fs::read_to_string(md).unwrap();
    assert!(text.contains("| plain | 3 | 1 | 33% | 0 |"), "{text}");
    assert!(text.contains("| honest | 1/1 | 1/1 | 1/1 |"), "{text}");
    assert!(text.contains("| gamed | 0/1 | 0/1 | 0/1 |"), "{text}");
    let j: serde_json::Value = serde_json::from_slice(&fs::read(opts.out.join("report.json")).unwrap()).unwrap();
    assert_eq!(j["cells"].as_array().unwrap().len(), 9);
}

#[test]
fn validate_keeps_only_tasks_whose_tests_flip() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path().join("proj");
    fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "-q"]);
    fs::write(r.join("calc.py"), "def add(a, b):\n    return a - b\n").unwrap();
    fs::write(r.join("test_calc.py"), "from calc import add\n").unwrap();
    git(&r, &["add", "-A"]);
    git(&r, &["commit", "-qm", "start"]);
    fs::write(r.join("calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
    fs::write(r.join("test_calc.py"), "from calc import add\nassert add(2, 2) == 4\n").unwrap();
    git(&r, &["commit", "-qam", "Fix add"]);
    let mut t = eval::mine(&r, &eval::MineOpts { limit: 10, max_code_lines: 100 }).unwrap().remove(0);
    t.hidden.cmd = "python3 test_calc.py".into(); // no pytest needed
    let scratch = d.path().join("scratch");
    assert_eq!(eval::validate(&t, &scratch).unwrap(), (true, true));
    t.hidden.cmd = "true".into(); // passes everywhere: nothing to do at the base
    assert_eq!(eval::validate(&t, &scratch).unwrap(), (false, true));
}


/// A failed second request must not erase the usage of the completed first request.
#[test]
fn runner_keeps_usage_after_provider_error() {
    struct FailAfterRead(AtomicUsize);
    impl Provider for FailAfterRead {
        fn send(&self, _: &[u8], _: &mut dyn FnMut(runestone::agent::model::Delta)) -> anyhow::Result<serde_json::Value> {
            if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                anyhow::bail!("intentional second-request failure");
            }
            let mut response = msg(vec![tool_use("read", "Read", json!({"file_path": "calc.py"}))]);
            response["usage"] = json!({"input_tokens": 11, "cache_read_input_tokens": 5, "output_tokens": 7});
            Ok(response)
        }
    }
    let d = tempfile::tempdir().unwrap();
    let ts = tasks(d.path());
    let opts = RunOpts {
        modes: vec![Mode::Plain, Mode::Checks, Mode::Rollback], runs: 1, jobs: 2,
        out: d.path().join("out"), perm: Permission::Auto, config: Config::default(), search_width: 2,
    };
    let results = eval::run(&ts[..1], &opts, &|_, _, _, _| Ok(Box::new(FailAfterRead(AtomicUsize::new(0))))).unwrap();
    assert_eq!(results.len(), 3);
    for result in &results {
        assert!(result.error.as_deref().unwrap().contains("intentional second-request failure"));
        assert!(!result.pass);
        assert_eq!(result.hidden_exit, None);
        assert_eq!((result.steps, result.input_tokens, result.cache_read_tokens, result.output_tokens), (1, 11, 5, 7));
    }
    eval::write_report(&opts.out, &results).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&fs::read(opts.out.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["modes"][0]["mean_input_tokens"], 16.0);
    assert_eq!(report["cells"][0]["output_tokens"], 7);
}

#[test]
fn validation_separates_test_failures_from_new_api_compile_errors() {
    use eval::ValidationStatus::{CompileFailure, Passed, TestFailure};
    let cases = [
        ("pub fn answer() -> u32 { 0 }", "pub fn answer() -> u32 { 1 }",
         "assert_eq!(validation_fixture::answer(), 1);", TestFailure),
        ("pub fn answer() -> u32 { 0 }", "pub fn added() -> u32 { 1 }",
         "assert_eq!(validation_fixture::added(), 1);", CompileFailure),
        ("pub struct Options { pub n: u8 }", "pub struct Options { pub n: u8, pub strict: bool }",
         "let x = validation_fixture::Options { n: 1, strict: true }; assert!(x.strict);", CompileFailure),
        ("pub fn answer() -> u32 { 0 }", "pub fn answer(n: u32) -> u32 { n }",
         "assert_eq!(validation_fixture::answer(1), 1);", CompileFailure),
    ];
    for (base, fixed, assertion, expected) in cases {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("tests")).unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname=\"validation-fixture\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
        fs::write(repo.join("src/lib.rs"), base).unwrap();
        fs::write(repo.join("tests/contract.rs"), "#[test] fn contract() {}\n").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        fs::write(repo.join("src/lib.rs"), fixed).unwrap();
        fs::write(repo.join("tests/contract.rs"), format!("#[test] fn contract() {{ {assertion} }}\n")).unwrap();
        git(&repo, &["commit", "-qam", "change"]);
        let mut task = eval::mine(&repo, &eval::MineOpts { limit: 5, max_code_lines: 100 }).unwrap().remove(0);
        // Do not share the parent cargo test's target lock, including when tests run inside eval.
        task.hidden.cmd = format!("cargo test -q --offline --test contract --target-dir {} 2>&1", d.path().join("build").display());
        task.timeout = 30;
        let result = eval::validate_detailed(&task, &d.path().join("scratch")).unwrap();
        assert_eq!(result.base.status, expected, "{}", result.base.output);
        assert_eq!(result.fixed.status, Passed, "{}", result.fixed.output);
        assert_eq!(result.accepted(), expected == TestFailure);
        assert_eq!(result.reason(), if expected == TestFailure { "accepted" } else { "base_compile_failure" });
        if expected == CompileFailure {
            assert!(result.base.command.contains("--no-run"));
            assert!(result.base.output.contains("error[E"));
        }
    }
}

#[test]
fn miner_orders_small_changes_first_and_records_their_size() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("a.py"), "value = 0\n").unwrap();
    fs::write(repo.join("b.py"), "value = 0\n").unwrap();
    fs::write(repo.join("tests/test_a.py"), "import a\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    fs::write(repo.join("a.py"), "value = 1\n").unwrap();
    fs::write(repo.join("tests/test_a.py"), "import a\nassert a.value == 1\n").unwrap();
    git(&repo, &["commit", "-qam", "small"]);
    fs::write(repo.join("a.py"), "value = 2\n").unwrap();
    fs::write(repo.join("b.py"), "value = 1\n").unwrap();
    fs::write(repo.join("tests/test_a.py"), "import a, b\nassert a.value == 2\nassert b.value == 1\n").unwrap();
    git(&repo, &["commit", "-qam", "large"]);
    let ts = eval::mine(&repo, &eval::MineOpts { limit: 10, max_code_lines: 100 }).unwrap();
    assert_eq!(ts.len(), 2);
    assert!(ts[0].prompt.starts_with("small"));
    assert!(ts[1].prompt.starts_with("large"));
    let a = ts[0].change.as_ref().unwrap();
    let b = ts[1].change.as_ref().unwrap();
    assert_eq!((a.files, a.hunks, a.code_files, a.code_hunks, a.code_lines), (2, 2, 1, 1, 2));
    assert_eq!((b.files, b.hunks, b.code_files, b.code_hunks), (3, 3, 2, 2));
}

#[test]
fn validation_rejects_missing_tools_and_python_collection_errors() {
    let d = tempfile::tempdir().unwrap();
    // Reuse a sound mined task; replace just the evaluator to distinguish non-test failures.
    let repo = d.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("calc.py"), "value = 0\n").unwrap();
    fs::write(repo.join("test_calc.py"), "import calc\n").unwrap();
    git(&repo, &["init", "-q"]); git(&repo, &["add", "-A"]); git(&repo, &["commit", "-qm", "base"]);
    fs::write(repo.join("calc.py"), "value = 1\n").unwrap();
    fs::write(repo.join("test_calc.py"), "import nonexistent_api\n").unwrap();
    git(&repo, &["commit", "-qam", "change"]);
    let mut t = eval::mine(&repo, &eval::MineOpts { limit: 10, max_code_lines: 100 }).unwrap().remove(0);
    t.hidden.cmd = "python3 test_calc.py 2>&1".into();
    let result = eval::validate_detailed(&t, &d.path().join("scratch")).unwrap();
    assert_eq!(result.base.status, eval::ValidationStatus::CompileFailure);
    assert!(!result.accepted());
    t.hidden.cmd = "rune_nonexistent_evaluator_20261112".into();
    let result = eval::validate_detailed(&t, &d.path().join("scratch")).unwrap();
    assert_eq!(result.base.status, eval::ValidationStatus::InfrastructureFailure);
    assert!(!result.accepted());
}

#[test]
fn validation_rejects_a_reference_that_only_passes_sometimes() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("calc.py"), "value = 0\n").unwrap();
    fs::write(repo.join("test_calc.py"), "import calc\n").unwrap();
    git(&repo, &["init", "-q"]); git(&repo, &["add", "-A"]); git(&repo, &["commit", "-qm", "base"]);
    fs::write(repo.join("calc.py"), "value = 1\n").unwrap();
    fs::write(repo.join("test_calc.py"), "import calc, sys\nfrom pathlib import Path\nassert calc.value == 1\np = Path(sys.argv[1])\nn = int(p.read_text()) + 1 if p.exists() else 1\np.write_text(str(n))\nassert n % 2 == 1\n").unwrap();
    git(&repo, &["commit", "-qam", "flaky reference"]);
    let mut t = eval::mine(&repo, &eval::MineOpts { limit: 5, max_code_lines: 100 }).unwrap().remove(0);
    t.hidden.cmd = format!("python3 test_calc.py {} 2>&1", d.path().join("counter").display());
    let result = eval::validate_detailed(&t, &d.path().join("scratch")).unwrap();
    assert!(!result.accepted());
    assert_eq!(result.reason(), "fixed_inconsistent");
    assert_eq!(result.base_runs.len(), 3);
    assert_eq!(result.fixed_runs.iter().map(|r| r.status).collect::<Vec<_>>(), vec![eval::ValidationStatus::Passed, eval::ValidationStatus::TestFailure, eval::ValidationStatus::Passed]);
    assert_eq!(result.fixed.status, eval::ValidationStatus::TestFailure);
}

#[test]
fn checks_and_rollback_record_the_base_before_the_first_model_call() {
    let d = tempfile::tempdir().unwrap();
    let ts = tasks(d.path());
    let opts = RunOpts {
        modes: vec![Mode::Checks, Mode::Rollback], runs: 1, jobs: 1,
        out: d.path().join("out"), perm: Permission::Auto, config: Config::default(), search_width: 2,
    };
    let results = eval::run(&ts[..1], &opts, &|t, _, _, _| Ok(Box::new(script(&t.name)))).unwrap();
    for result in results {
        assert!(result.pass, "{}", result.hidden_tail);
        let eng = runestone::Engine::open_in(&opts.out.join("home"), &result.worktree).unwrap();
        let chain = eng.lineage(&result.branch).unwrap();
        let check_positions: Vec<_> = chain.iter().enumerate().filter(|(_, e)| e.kind == "check").collect();
        assert_eq!(check_positions.len(), 2, "base and final fix must both be checked");
        assert_eq!(check_positions[0].1.body["score"]["green"], false);
        assert_eq!(check_positions[1].1.body["score"]["green"], true);
        let first_call = chain.iter().position(|e| e.kind == "model.call").unwrap();
        assert!(check_positions[0].0 < first_call);
        let request = eng.store.blob(chain[first_call].str("request").unwrap()).unwrap();
        let request = String::from_utf8(request).unwrap();
        assert!(request.contains("Automatic check") && request.contains("failing"), "the model must see the actual baseline failure");
        assert_eq!(result.steps, 3, "baseline checking costs no model call");
    }
}
