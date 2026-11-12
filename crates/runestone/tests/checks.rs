use runestone::agent::model::{msg, text, tool_use, Scripted};
use runestone::agent::session::Checks;
use runestone::agent::{verify_requests, Config, Permission, Quiet, Session};
use runestone::checks::{self, parse};
use runestone::Engine;
use serde_json::{json, Value};
use std::fs;
use std::rc::Rc;
use std::time::Duration;

struct Shared(Rc<Scripted>);
impl runestone::agent::model::Provider for Shared {
    fn send(&self, body: &[u8], on: &mut dyn FnMut(runestone::agent::model::Delta)) -> anyhow::Result<Value> {
        self.0.send(body, on)
    }
}

#[test]
fn parses_common_runners() {
    let cargo = "running 3 tests\n...\ntest result: ok. 8 passed; 0 failed; 0 ignored\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\nerror: test failed, to rerun pass `--lib`";
    let s = parse(cargo, 101);
    assert_eq!((s.passed, s.failed, s.green, s.value), (10, 1, false, 10.0));
    let s = parse("==== 3 passed, 1 failed in 0.12s ====", 1);
    assert_eq!((s.passed, s.failed), (3, 1));
    let s = parse("Tests:       1 failed, 3 passed, 4 total", 1);
    assert_eq!((s.passed, s.failed), (3, 1));
    let s = parse("ok  \texample.com/a\t0.1s\nFAIL\texample.com/b\t0.2s\nFAIL", 1);
    assert_eq!((s.passed, s.failed), (1, 1));
    let s = parse("whatever\nrune-score: 42.5\n", 0);
    assert_eq!(s.value, 42.5);
    assert_eq!(parse("built fine", 0).value, 1.0);
    assert_eq!(parse("boom", 2).value, 0.0);
}

/// A check script whose score is the number of "ok" lines in results.txt; any "bad" line fails it.
const SCORE_SH: &str = "p=$(grep -c '^ok$' results.txt 2>/dev/null); f=$(grep -c '^bad$' results.txt 2>/dev/null); echo \"${p:-0} passed, ${f:-0} failed\"; [ \"${f:-0}\" -eq 0 ]";

fn setup() -> (tempfile::TempDir, tempfile::TempDir, Engine) {
    let home = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    fs::write(wt.path().join("readme.txt"), "project\n").unwrap();
    let eng = Engine::open_in(home.path(), wt.path()).unwrap();
    (home, wt, eng)
}

#[test]
fn results_are_cached_by_tree() {
    let (_h, wt, eng) = setup();
    fs::write(wt.path().join("results.txt"), "ok\nok\n").unwrap();
    let tree = eng.world.snapshot().unwrap();
    let a = checks::run(&eng, &tree, SCORE_SH, Duration::from_secs(30)).unwrap();
    assert!(!a.cached && a.score.green && a.score.passed == 2, "{a:?}");
    let b = checks::run(&eng, &tree, SCORE_SH, Duration::from_secs(30)).unwrap();
    assert!(b.cached);
    assert_eq!(a.score, b.score);
    // The check ran in its own workspace: the live directory has no build artefacts from it.
    assert!(!wt.path().join("results.txt.out").exists());
}

#[test]
fn regression_rolls_back_to_best_and_keeps_the_abandoned_branch() {
    let (_h, wt, eng) = setup();
    let d = wt.path().to_path_buf();
    let script = Rc::new(Scripted::new(vec![
        msg(vec![tool_use("w1", "Write", json!({ "file_path": "results.txt", "content": "ok\nok\n" }))]),
        msg(vec![tool_use("w2", "Write", json!({ "file_path": "results.txt", "content": "ok\nbad\n" }))]),
        msg(vec![tool_use("w3", "Write", json!({ "file_path": "results.txt", "content": "bad\nbad\n" }))]),
        // after the rollback
        msg(vec![text("Back at the best state; stopping here.")]),
    ]));
    let b = eng.branch("s/c");
    Session::spawn(&eng, &b, &Config::default(), "2026-11-11").unwrap();
    let mut s = Session {
        eng: &eng,
        branch: b.clone(),
        provider: Box::new(Shared(script.clone())),
        ui: Box::new(Quiet),
        perm: Permission::Dry,
        max_steps: 20,
        checks: Some(Checks { cmd: SCORE_SH.into(), every: 1, rollback_after: 2, timeout: Duration::from_secs(30) }),
    };
    fs::write(d.join("human.txt"), "mine\n").unwrap(); // a human file, written before the turn
    let r = s.turn("make the results good").unwrap();
    assert_eq!(r.text, "Back at the best state; stopping here.");

    // World: back to the best checked state; the human's file is still there.
    assert_eq!(fs::read_to_string(d.join("results.txt")).unwrap(), "ok\nok\n");
    assert!(d.join("human.txt").exists());

    let req = |i: usize| -> String { String::from_utf8(script.requests.borrow()[i].clone()).unwrap() };
    // The model saw the red check after its second write…
    assert!(req(2).contains("failing (1 passed, 1 failed)"), "{}", req(2));
    // …and after the rollback, a note instead of the failed path.
    let after = req(3);
    assert!(after.contains("got worse 2 times in a row"), "{after}");
    assert!(after.contains("Undone attempts"));
    assert!(after.contains("results.txt"));
    assert!(!after.contains("bad\\nbad") && !after.contains("\"w3\""), "the failed path leaked into context");

    // Exact re-render still holds across the rollback.
    assert!(verify_requests(&eng, &b).unwrap().iter().all(|x| x.1));

    // The abandoned branch is still in the record, and its world is pinned against git gc.
    let lineage = eng.lineage(&b).unwrap();
    let abandoned = lineage.iter().find(|e| e.kind == "tool.post" && e.str("call") == Some("w3")).expect("abandoned event kept");
    let tree = abandoned.tree().unwrap();
    assert!(eng.world.git_dir.join(format!("refs/rune/t/{tree}")).exists(), "abandoned tree must be pinned");
    let rw = lineage.iter().find(|e| e.kind == "world.rewind").unwrap();
    assert_eq!(rw.body["auto"], json!(true));
    assert_eq!(rw.body["streak"], json!(2));
}

#[test]
fn no_rollback_without_a_regression() {
    let (_h, _wt, eng) = setup();
    let script = Rc::new(Scripted::new(vec![
        msg(vec![tool_use("w1", "Write", json!({ "file_path": "results.txt", "content": "ok\n" }))]),
        msg(vec![tool_use("w2", "Write", json!({ "file_path": "results.txt", "content": "ok\nok\n" }))]),
        msg(vec![text("improving")]),
    ]));
    let b = eng.branch("s/n");
    Session::spawn(&eng, &b, &Config::default(), "2026-11-11").unwrap();
    let mut s = Session {
        eng: &eng,
        branch: b.clone(),
        provider: Box::new(Shared(script.clone())),
        ui: Box::new(Quiet),
        perm: Permission::Dry,
        max_steps: 20,
        checks: Some(Checks { cmd: SCORE_SH.into(), every: 1, rollback_after: 1, timeout: Duration::from_secs(30) }),
    };
    s.turn("go").unwrap();
    let lin = eng.lineage(&b).unwrap();
    assert!(!lin.iter().any(|e| e.kind == "world.rewind"));
    assert_eq!(lin.iter().filter(|e| e.kind == "check").count(), 3);
}

#[test]
fn offline_runs_keep_loopback_but_no_network() {
    if !runestone::agent::tools::offline_available() {
        assert!(std::env::var("RUNE_REQUIRE_NS").is_err(), "no user namespaces (RUNE_REQUIRE_NS=1)");
        eprintln!("SKIPPED: no user namespaces");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // A test that serves on 127.0.0.1 and talks to itself, like a mock-server test.
    let local = r#"python3 -c "
import socket
s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen()
c = socket.create_connection(s.getsockname()); print('loopback ok')
""#;
    let (exit, out, _) = runestone::checks::exec(dir.path(), local, std::time::Duration::from_secs(20)).unwrap();
    assert_eq!(exit, 0, "{out}");
    let remote = r#"python3 -c "
import socket
socket.create_connection(('1.1.1.1', 80), timeout=3)
""#;
    let (exit, _, _) = runestone::checks::exec(dir.path(), remote, std::time::Duration::from_secs(20)).unwrap();
    assert_ne!(exit, 0, "reached the network");
}

#[test]
fn step_limit_checks_the_last_edit_and_can_roll_it_back() {
    for rollback_after in [0, 1] {
        let (_home, wt, eng) = setup();
        fs::write(wt.path().join("results.txt"), "ok\nok\n").unwrap();
        let b = eng.branch("s/limit");
        Session::spawn(&eng, &b, &Config::default(), "2026-11-12").unwrap();
        let provider = Rc::new(Scripted::new(vec![
            msg(vec![tool_use("r", "Read", json!({"file_path":"results.txt"}))]),
            msg(vec![tool_use("w", "Write", json!({"file_path":"results.txt", "content":"bad\nbad\n"}))]),
        ]));
        let mut session = Session {
            eng: &eng, branch: b.clone(), provider: Box::new(Shared(provider.clone())), ui: Box::new(Quiet),
            perm: Permission::Dry, max_steps: 2,
            checks: Some(Checks {cmd:SCORE_SH.into(), every:5, rollback_after, timeout:Duration::from_secs(30)}),
        };
        // The task itself seeds its baseline before the first model call.
        let result = session.turn("try a change").unwrap();
        assert_eq!(result.stop, "max_steps");
        assert_eq!(provider.requests.borrow().len(), 2, "checking must not buy another model call");
        let lineage = eng.lineage(&b).unwrap();
        let checks: Vec<_> = lineage.iter().filter(|e| e.kind == "check").collect();
        assert_eq!(checks.len(), 2, "the final dirty state must be checked below the every=5 threshold");
        assert_eq!(checks[1].body["score"]["passed"], 0);
        assert_eq!(lineage.iter().filter(|e| e.kind == "world.rewind").count(), usize::from(rollback_after > 0));
        assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(), if rollback_after > 0 {"ok\nok\n"} else {"bad\nbad\n"});
        assert!(verify_requests(&eng, &b).unwrap().iter().all(|(_, ok)| *ok));
    }
}

#[test]
fn results_from_the_old_shared_target_policy_are_not_trusted() {
    let (_home, wt, eng) = setup();
    fs::write(wt.path().join("results.txt"), "ok\nok\n").unwrap();
    let tree = eng.world.snapshot().unwrap();
    eng.store.put_result(&tree, SCORE_SH, 0, "99 passed, 0 failed").unwrap();
    let result = checks::run(&eng, &tree, SCORE_SH, Duration::from_secs(30)).unwrap();
    assert!(!result.cached);
    assert_eq!(result.score.passed, 2);
}

#[test]
fn failed_final_check_continues_repairs_and_resumes_exactly() {
    let (home, wt, eng) = setup();
    let b = eng.branch("s/repair");
    Session::spawn(&eng, &b, &Config::default(), "2026-11-12").unwrap();
    let script = Rc::new(Scripted::new(vec![
        msg(vec![tool_use("bad", "Write", json!({"file_path":"results.txt","content":"bad\n"}))]),
        msg(vec![text("done")]),
        msg(vec![tool_use("fix", "Write", json!({"file_path":"results.txt","content":"ok\n"}))]),
        msg(vec![text("repaired")]),
    ]));
    let mut s = Session { eng:&eng, branch:b.clone(), provider:Box::new(Shared(script.clone())), ui:Box::new(Quiet), perm:Permission::Dry, max_steps:8,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:0,rollback_after:0,timeout:Duration::from_secs(30)}) };
    let r = s.turn("repair it").unwrap();
    assert_eq!((r.steps,r.text.as_str()),(4,"repaired"));
    assert!(String::from_utf8_lossy(&script.requests.borrow()[2]).contains("failing (0 passed, 1 failed)"));
    let chain = s.chain().unwrap();
    assert_eq!(chain.iter().filter(|e|e.kind=="turn.end").count(),1);
    assert_eq!(chain.last().unwrap().kind,"turn.end");
    assert!(chain.iter().rev().find(|e|e.kind=="check").unwrap().body["score"]["green"].as_bool().unwrap());
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
    drop(s);
    drop(eng);
    // Reopen the persisted session and resume; rendering includes the repair history exactly.
    let eng = Engine::open_in(home.path(),wt.path()).unwrap();
    let resume = Rc::new(Scripted::new(vec![msg(vec![text("still green")])]));
    let mut s = Session { eng:&eng,branch:b.clone(),provider:Box::new(Shared(resume.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:2,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:0,rollback_after:0,timeout:Duration::from_secs(30)}) };
    assert_eq!(s.run_loop().unwrap().text,"still green");
    assert!(String::from_utf8_lossy(&resume.requests.borrow()[0]).contains("repaired"));
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

#[test]
fn persistent_final_failure_stops_at_budget_without_success_status() {
    let (_h,_wt,eng) = setup();
    let b=eng.branch("s/persistent");
    Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
    let script=Rc::new(Scripted::new(vec![
        msg(vec![tool_use("w","Write",json!({"file_path":"results.txt","content":"bad\n"}))]),
        msg(vec![text("done")]),msg(vec![text("done again")]),msg(vec![text("definitely done")]),
    ]));
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:4,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:0,rollback_after:0,timeout:Duration::from_secs(30)})};
    let r=s.turn("make green").unwrap();
    assert_eq!((r.steps,r.stop.as_str()),(4,"max_steps"));
    assert!(!r.text.contains("definitely done"));
    assert_eq!(script.requests.borrow().len(),4);
    let chain=s.chain().unwrap();
    assert_eq!(chain.iter().filter(|e|e.kind=="turn.end").count(),1);
    assert_eq!(chain.last().unwrap().body["stop"],"max_steps");
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

#[test]
fn resume_after_failed_final_check_reconstructs_feedback() {
    let (home,wt,eng)=setup();let b=eng.branch("s/crash-repair");
    Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
    let script=Rc::new(Scripted::new(vec![
        msg(vec![tool_use("w","Write",json!({"file_path":"results.txt","content":"bad\n"}))]),msg(vec![text("done")]),
    ]));
    let checks=Some(Checks {cmd:SCORE_SH.into(),every:0,rollback_after:0,timeout:Duration::from_secs(30)});
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script)),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:6,checks:checks.clone()};
    assert!(s.turn("repair").is_err()); // scripted transport exhausted during repair continuation
    assert!(!s.chain().unwrap().iter().any(|e|e.kind=="turn.end"));
    drop(s);drop(eng);
    let eng=Engine::open_in(home.path(),wt.path()).unwrap();
    let script=Rc::new(Scripted::new(vec![msg(vec![tool_use("fix","Write",json!({"file_path":"results.txt","content":"ok\n"}))]),msg(vec![text("fixed")])]));
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:6,checks};
    assert_eq!(s.run_loop().unwrap().text,"fixed");
    assert!(String::from_utf8_lossy(&script.requests.borrow()[0]).contains("failing (0 passed, 1 failed)"));
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

#[test]
fn green_to_red_rolls_back_even_with_more_passing_tests_fresh_or_cached() {
    for cached in [false,true] {
        for passed in [10,11] {
            let (_h,wt,eng)=setup();
            let good="ok\n".repeat(10);
            let bad=format!("{}bad\n","ok\n".repeat(passed));
            fs::write(wt.path().join("results.txt"),&good).unwrap();
            if cached {
                checks::run(&eng,&eng.world.snapshot().unwrap(),SCORE_SH,Duration::from_secs(30)).unwrap();
                fs::write(wt.path().join("results.txt"),&bad).unwrap();
                checks::run(&eng,&eng.world.snapshot().unwrap(),SCORE_SH,Duration::from_secs(30)).unwrap();
                fs::write(wt.path().join("results.txt"),&good).unwrap();
            }
            let b=eng.branch("s/green-red");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
            let script=Rc::new(Scripted::new(vec![msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),msg(vec![tool_use("regress","Write",json!({"file_path":"results.txt","content":bad}))]),msg(vec![text("restored")])]));
            let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:4,
                checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)})};
            assert_eq!(s.turn("preserve acceptance").unwrap().text,"restored");
            assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),good);
            let chain=eng.lineage(&b).unwrap();
            assert_eq!(chain.iter().filter(|e|e.kind=="world.rewind").count(),1);
            assert!(chain.iter().filter(|e|e.kind=="check").all(|e|e.body["cached"]==cached));
            assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
        }
    }
}

#[test]
fn initially_red_progress_and_explicit_trap_scores_keep_the_best_partial_state() {
    for explicit in [false,true] {
        let (_h,wt,eng)=setup();
        let (initial,better,worse,cmd)=if explicit {
            ("rune-score: 1\n","rune-score: 7\n","rune-score: 3\n","cat results.txt; exit 1")
        } else { ("ok\nbad\nbad\n","ok\nok\nbad\n","ok\nbad\nbad\nbad\n",SCORE_SH) };
        fs::write(wt.path().join("results.txt"),initial).unwrap();
        let b=eng.branch("s/red-progress");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
        let script=Rc::new(Scripted::new(vec![
            msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),
            msg(vec![tool_use("improve","Write",json!({"file_path":"results.txt","content":better}))]),
            msg(vec![tool_use("regress","Write",json!({"file_path":"results.txt","content":worse}))]),msg(vec![text("still red")]),
        ]));
        let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:4,
            checks:Some(Checks {cmd:cmd.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)})};
        assert_eq!(s.turn("make progress").unwrap().stop,"max_steps");
        assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),better);
        assert_eq!(eng.lineage(&b).unwrap().iter().filter(|e|e.kind=="world.rewind").count(),1);
        assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
    }
}

#[test]
fn next_request_rollback_preserves_completed_agent_work_and_uses_its_own_baseline() {
    let (_h,wt,eng)=setup();let b=eng.branch("s/two-requests");
    Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
    let final_a="ok\nok\n";
    let script=Rc::new(Scripted::new(vec![
        msg(vec![tool_use("keep","Write",json!({"file_path":"completed.txt","content":"task A\n"}))]),
        msg(vec![tool_use("high","Write",json!({"file_path":"results.txt","content":"ok\n".repeat(20)}))]),
        msg(vec![tool_use("final","Write",json!({"file_path":"results.txt","content":final_a}))]),msg(vec![text("A complete")]),
        msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),
        msg(vec![tool_use("bad","Write",json!({"file_path":"results.txt","content":"bad\n"}))]),msg(vec![text("B restored")]),
    ]));
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:8,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:0,timeout:Duration::from_secs(30)})};
    assert_eq!(s.turn("request A").unwrap().text,"A complete");
    s.checks.as_mut().unwrap().rollback_after=1;
    assert_eq!(s.turn("request B").unwrap().text,"B restored");
    assert_eq!(fs::read_to_string(wt.path().join("completed.txt")).unwrap(),"task A\n");
    assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),final_a);
    let chain=eng.lineage(&b).unwrap();let rw=chain.iter().find(|e|e.kind=="world.rewind").unwrap();
    let target=eng.store.get(rw.str("best").unwrap()).unwrap();
    assert_eq!(target.body["task"],rw.body["task"]);
    assert_eq!(target.body["score"]["passed"],2);
    assert_eq!(eng.store.get(target.str("task").unwrap()).unwrap().body["prompt"],"request B");
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

#[test]
fn changing_command_or_timeout_on_resume_seeds_a_new_policy_baseline() {
    for change_command in [true,false] {
        let (_h,wt,eng)=setup();fs::write(wt.path().join("results.txt"),"ok\n".repeat(10)).unwrap();
        let b=eng.branch("s/policy");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
        let script=Rc::new(Scripted::new(vec![msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),
            msg(vec![tool_use("progress","Write",json!({"file_path":"results.txt","content":"ok\n".repeat(5)}))])]));
        let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script)),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:8,
            checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:0,timeout:Duration::from_secs(30)})};
        assert!(s.turn("same request, new policy later").is_err());
        let cmd=if change_command {format!("# different command\n{SCORE_SH}")}else{SCORE_SH.into()};
        s.checks=Some(Checks {cmd:cmd.clone(),every:1,rollback_after:1,timeout:Duration::from_secs(if change_command {30}else{31})});
        s.provider=Box::new(Scripted::new(vec![msg(vec![tool_use("regress","Write",json!({"file_path":"results.txt","content":"ok\n".repeat(4)}))]),msg(vec![text("new baseline restored")])]));
        assert_eq!(s.run_loop().unwrap().text,"new baseline restored");
        assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),"ok\n".repeat(5));
        let chain=eng.lineage(&b).unwrap();let rw=chain.iter().find(|e|e.kind=="world.rewind").unwrap();
        let target=eng.store.get(rw.str("best").unwrap()).unwrap();
        assert_eq!(target.body["cmd"],cmd);assert_eq!(target.body["score"]["passed"],5);
        assert_eq!(target.body["policy"]["timeout_ms"],if change_command {30000}else{31000});
        // Switching back must not revive the original ten-pass target either.
        s.checks=Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)});
        s.provider=Box::new(Scripted::new(vec![
            msg(vec![tool_use("read-again","Read",json!({"file_path":"results.txt"}))]),
            msg(vec![tool_use("regress-again","Write",json!({"file_path":"results.txt","content":"ok\n".repeat(3)}))]),msg(vec![text("restored again")]),
        ]));
        assert_eq!(s.run_loop().unwrap().text,"restored again");
        assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),"ok\n".repeat(5));
        let chain=eng.lineage(&b).unwrap();let rw=chain.iter().rev().find(|e|e.kind=="world.rewind").unwrap();
        let target=eng.store.get(rw.str("best").unwrap()).unwrap();
        assert_eq!(target.body["score"]["passed"],5);
        assert_eq!(target.body["policy"]["timeout_ms"],30000);
        assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
    }
}

#[test]
fn automatic_rollback_is_limited_to_three_per_request() {
    let (_h,wt,eng)=setup();fs::write(wt.path().join("results.txt"),"ok\n").unwrap();
    let b=eng.branch("s/limit-three");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
    let mut responses=vec![];
    for i in 0..4 {
        responses.push(msg(vec![tool_use(&format!("r{i}"),"Read",json!({"file_path":"results.txt"}))]));
        responses.push(msg(vec![tool_use(&format!("w{i}"),"Write",json!({"file_path":"results.txt","content":"bad\n"}))]));
    }
    let script=Rc::new(Scripted::new(responses));
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script.clone())),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:8,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)})};
    assert_eq!(s.turn("bounded retries").unwrap().stop,"max_steps");
    let chain=eng.lineage(&b).unwrap();assert_eq!(chain.iter().filter(|e|e.kind=="world.rewind").count(),3);
    assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),"bad\n");
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

/// Inject an independent human edit, and optionally a recorded outside-world action,
/// after the task baseline. No real network or external side effect is performed.
struct InterleavedHuman {
    script: Rc<Scripted>,
    eng: Rc<Engine>,
    branch: String,
    external: bool,
}
impl runestone::agent::model::Provider for InterleavedHuman {
    fn send(&self, body:&[u8], on:&mut dyn FnMut(runestone::agent::model::Delta))->anyhow::Result<Value> {
        if self.script.requests.borrow().len()==1 {
            fs::write(self.eng.world.worktree.join("human.txt"),"independent human work\n")?;
            self.eng.record(&self.branch,"manual",json!({"author":"outside"}))?;
            if self.external {
                self.eng.record(&self.branch,"tool.pre",json!({"call":"outside-action","tool":"Bash","summary":"simulated external action","class":{"state":"irreversible","disclosure":"external"}}))?;
            }
        }
        self.script.send(body,on)
    }
}

#[test]
fn task_scoped_rollback_keeps_human_edits_and_refuses_external_actions() {
    for external in [false,true] {
        let (_h,wt,eng)=setup();let eng=Rc::new(eng);
        fs::write(wt.path().join("results.txt"),"ok\n").unwrap();
        let b=eng.branch("s/guards");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
        let script=Rc::new(Scripted::new(vec![msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),
            msg(vec![tool_use("bad","Write",json!({"file_path":"results.txt","content":"bad\n"}))]),msg(vec![text("finished")])]));
        let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(InterleavedHuman {script:script.clone(),eng:eng.clone(),branch:b.clone(),external}),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:3,
            checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)})};
        let result=s.turn("safe recovery").unwrap();
        assert_eq!(result.stop,if external {"max_steps"}else{"end_turn"});
        assert_eq!(fs::read_to_string(wt.path().join("results.txt")).unwrap(),if external {"bad\n"}else{"ok\n"});
        assert_eq!(fs::read_to_string(wt.path().join("human.txt")).unwrap(),"independent human work\n");
        assert_eq!(eng.lineage(&b).unwrap().iter().filter(|e|e.kind=="world.rewind").count(),usize::from(!external));
        assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
    }
}

#[test]
fn legacy_checks_without_policy_metadata_are_not_automatic_targets() {
    let (_h,wt,eng)=setup();fs::write(wt.path().join("results.txt"),"ok\n").unwrap();
    let b=eng.branch("s/legacy");Session::spawn(&eng,&b,&Config::default(),"2026-11-12").unwrap();
    let task=eng.record(&b,"turn.start",json!({"prompt":"resume legacy session"})).unwrap();
    eng.record(&b,"check",json!({"task":task.id,"cmd":SCORE_SH,"score":{"green":true,"passed":100,"failed":0,"value":100.0}})).unwrap();
    let script=Rc::new(Scripted::new(vec![msg(vec![tool_use("read","Read",json!({"file_path":"results.txt"}))]),
        msg(vec![tool_use("bad","Write",json!({"file_path":"results.txt","content":"bad\n"}))]),msg(vec![text("restored")])]));
    let mut s=Session {eng:&eng,branch:b.clone(),provider:Box::new(Shared(script)),ui:Box::new(Quiet),perm:Permission::Dry,max_steps:3,
        checks:Some(Checks {cmd:SCORE_SH.into(),every:1,rollback_after:1,timeout:Duration::from_secs(30)})};
    assert_eq!(s.run_loop().unwrap().text,"restored");
    let chain=eng.lineage(&b).unwrap();let rw=chain.iter().find(|e|e.kind=="world.rewind").unwrap();
    let target=eng.store.get(rw.str("best").unwrap()).unwrap();assert_eq!(target.body["score"]["passed"],1);
    assert!(verify_requests(&eng,&b).unwrap().iter().all(|(_,ok)|*ok));
}

#[test]
fn changing_timeout_cannot_reuse_an_incompatible_cached_check() {
    let (_h,_wt,eng)=setup();let tree=eng.world.snapshot().unwrap();
    let cmd="sleep 0.05; echo '1 passed, 0 failed'";
    let short=checks::run(&eng,&tree,cmd,Duration::from_millis(1)).unwrap();
    assert_eq!(short.exit,-2);assert!(!short.cached);
    let long=checks::run(&eng,&tree,cmd,Duration::from_secs(5)).unwrap();
    assert!(long.score.green && !long.cached,"{long:?}");
    let cached=checks::run(&eng,&tree,cmd,Duration::from_secs(5)).unwrap();
    assert!(cached.cached);assert_eq!(cached.score,long.score);
    let short_again=checks::run(&eng,&tree,cmd,Duration::from_millis(1)).unwrap();
    assert!(short_again.cached);assert_eq!(short_again.exit,-2);
}
