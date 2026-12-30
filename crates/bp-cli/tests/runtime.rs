//! Process-level checks for the public JSONL contract. The executable only
//! sees a temporary HOME, a disposable project and a scripted loopback model.

use bp_core::testkit::{self, Mock};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

struct Fixture {
    home: tempfile::TempDir,
    project: PathBuf,
    mock: Mock,
}

impl Fixture {
    async fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("test project");
        std::fs::create_dir(&project).unwrap();
        let cfg = home.path().join("config");
        std::fs::create_dir(&cfg).unwrap();
        let mock = Mock::default();
        let url = mock.serve().await;
        std::fs::write(cfg.join("config.toml"), format!(
            "model='mock/deepseek-v4.1-flash'\nformat=false\nskills=false\nmemory=false\nsummary=false\n[lsp]\nenabled=false\n[provider.mock]\nbase_url='{url}'\nmodels=['deepseek-v4.1-flash']\n"
        )).unwrap();
        Self { home, project, mock }
    }

    fn bp(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_bp"));
        c.env_clear().env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.home.path()).env("BP_HOME", self.home.path().join("state"))
            .env("BP_CONFIG_DIR", self.home.path().join("config"))
            .current_dir(&self.project).kill_on_drop(true);
        c
    }

    fn rpc(&self) -> Client {
        let mut child = self.bp().args(["--rpc", "--origin", "test"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Client { child, lines, next_id: 0, seq: 0 }
    }

    fn repo(&self) {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&self.project)
                .env("HOME", self.home.path()).args(args).output().unwrap();
            assert!(out.status.success(), "{:?}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        std::fs::write(self.project.join("tracked.txt"), "base").unwrap();
        git(&["add", "--", "tracked.txt"]);
        git(&["-c", "user.name=Tester", "-c", "user.email=test@example.org", "commit", "-qm", "base"]);
    }

    async fn print(&self, args: &[&str], expected: i32) -> Value {
        let out = tokio::time::timeout(Duration::from_secs(15),
            self.bp().args(["--json", "--origin", "test"]).args(args).output()).await.unwrap().unwrap();
        assert_eq!(out.status.code(), Some(expected), "{}", String::from_utf8_lossy(&out.stderr));
        let events: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(events[0]["type"], "session_info");
        assert_eq!(events.last().unwrap()["type"], "agent_end");
        let reports: Vec<_> = events.iter().filter(|e| e["type"] == "run_result").collect();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["exit_code"], expected);
        reports[0].clone()
    }
}

struct Client {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u32,
    seq: u64,
}

impl Client {
    async fn event(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line()).await.expect("rpc stalled").unwrap().expect("unexpected EOF");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["type"] != "response" {
            if v["type"] == "session_info" { self.seq = 0; }
            assert_eq!(v["seq"], self.seq + 1, "{v}");
            self.seq += 1;
        }
        v
    }

    async fn request(&mut self, mut cmd: Value) -> Value {
        self.next_id += 1;
        cmd["id"] = json!(self.next_id);
        self.child.stdin.as_mut().unwrap().write_all(format!("{cmd}\n").as_bytes()).await.unwrap();
        loop {
            let v = self.event().await;
            if v["type"] == "response" {
                assert_eq!(v["id"], self.next_id);
                assert_eq!(v["command"], cmd["type"]);
                return v;
            }
        }
    }

    async fn ok(&mut self, cmd: Value) -> Value {
        let r = self.request(cmd).await;
        assert_eq!(r["success"], true, "{r}");
        r["data"].clone()
    }

    async fn settled(&mut self) -> Value {
        let mut result = None;
        loop {
            let v = self.event().await;
            if v["type"] == "run_result" { result = Some(v); continue; }
            if v["type"] == "state" && v["message"] == "settled" { return result.expect("settled before run_result"); }
        }
    }

    async fn close(mut self) {
        drop(self.child.stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await.unwrap().unwrap();
        assert!(status.success());
    }
}

#[tokio::test]
async fn rpc_keeps_legacy_controls_and_can_fork_switch_and_replay() {
    let f = Fixture::new().await;
    f.mock.push(testkit::text("answer"));
    let mut client = f.rpc();
    let first = client.event().await;
    assert_eq!(first["protocol_version"], 2);
    let state = client.ok(json!({"type":"get_state"})).await;
    assert_eq!(state["session_id"], first["session_id"]);
    assert_eq!(state["messages"], 0);
    assert_eq!(state["model"], "mock/deepseek-v4.1-flash");
    assert!(state["cwd"].as_str().unwrap().ends_with("test project"));
    let b = client.ok(json!({"type":"budget.set","limit_usd":2})).await;
    assert_eq!(b["limit_usd"], 2.);
    assert_eq!(client.request(json!({"type":"budget.set","limit_usd":-2})).await["success"], false);
    client.ok(json!({"type":"goal.start","verify":"true","client_id":"first","verify_timeout_secs":2})).await;
    let result = client.settled().await;
    assert_eq!(result["status"], "verified");
    assert_eq!(result["client_id"], "first");
    assert_eq!(result["verification"]["exit_code"], 0);
    let snap = client.ok(json!({"type":"state.snapshot"})).await;
    assert_eq!(snap["history"].as_array().unwrap().len(), 2);
    assert_eq!(snap["last_result"]["status"], "verified");
    let replay = client.ok(json!({"type":"events.replay","after_seq":1,"stream_id":first["stream_id"]})).await;
    assert_eq!(replay["gap"], false);
    assert_eq!(replay["events"].as_array().unwrap().last().unwrap()["message"], "settled");

    let fork = client.ok(json!({"type":"session.fork","title":"review branch"})).await;
    let list = client.ok(json!({"type":"session.list"})).await;
    assert!(list["sessions"].as_array().unwrap().iter().any(|row| row["id"] == fork["session_id"]));
    client.ok(json!({"type":"session.resume","session_id":fork["session_id"]})).await;
    assert_eq!(client.event().await["session_id"], fork["session_id"]);
    let replay = client.ok(json!({"type":"events.replay","after_seq":1,"stream_id":first["stream_id"]})).await;
    assert_eq!(replay["gap"], true);
    let msgs = client.ok(json!({"type":"get_messages"})).await;
    assert_eq!(msgs.as_array().unwrap().len(), 2);
    client.ok(json!({"type":"set_thinking","level":"low"})).await;
    client.ok(json!({"type":"session.resume","session_id":first["session_id"]})).await;
    assert_eq!(client.event().await["session_id"], first["session_id"]);
    assert_eq!(client.ok(json!({"type":"state.snapshot"})).await["last_result"]["status"], "verified");
    client.close().await;
}

#[tokio::test]
async fn rpc_undo_redo_guarded_file_restore_and_compaction() {
    let f = Fixture::new().await;
    f.mock.push(testkit::call("w", "write", json!({"filePath":"demo.txt","content":"written by agent\n"})));
    f.mock.push(testkit::text("done"));
    f.mock.push(testkit::text("compressed"));
    let file = f.project.join("demo.txt");
    let mut c = f.rpc();
    c.ok(json!({"type":"turn.start","message":"x".repeat(12000)})).await;
    let r = c.settled().await;
    assert_eq!(r["files"], json!(["demo.txt"]));
    let list = c.ok(json!({"type":"diff.list"})).await;
    let diff = c.ok(json!({"type":"diff.show"})).await;
    assert!(diff["diff"].as_str().unwrap().contains("+written by agent"));
    c.ok(json!({"type":"undo"})).await;
    assert!(!file.exists());
    c.ok(json!({"type":"redo"})).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "written by agent\n");
    std::fs::write(&file, "my edit").unwrap();
    let restore = json!({"type":"diff.restore","files":["demo.txt"],"after":list["changes"][0]["after"]});
    assert_eq!(c.request(restore.clone()).await["success"], false);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "my edit");
    std::fs::write(&file, "written by agent\n").unwrap();
    c.ok(restore).await;
    assert!(!file.exists());
    assert_eq!(c.ok(json!({"type":"diff.list"})).await["changes"], json!([]));
    let compact = c.ok(json!({"type":"compact"})).await;
    assert!(compact["tokens_after"].as_u64().is_some());
    assert!(f.mock.requests().iter().any(testkit::is_summary_request));
    c.close().await;
}

#[tokio::test]
async fn print_preserves_non_success_and_timeout_exit_codes() {
    let f = Fixture::new().await;
    f.mock.push(testkit::text("done"));
    let r = f.print(&["--max-steps", "1", "-p", "go"], 3).await;
    assert_eq!(r["status"], "max_steps");
    f.mock.push(testkit::text("ok"));
    let r = f.print(&["-p", "/goal --verify true"], 0).await;
    assert_eq!(r["status"], "verified");
    f.mock.push(testkit::text("ok"));
    let r = f.print(&["--timeout", "1", "-p", "/goal --verify 'sleep 20'"], 124).await;
    assert_eq!(r["status"], "timeout");
}

#[tokio::test]
async fn resumed_session_cannot_escape_the_requested_worktree() {
    let f = Fixture::new().await;
    f.repo();
    f.mock.push(testkit::text("hi"));
    let first = f.print(&["-p", "first"], 0).await;
    f.mock.push(testkit::call("w", "write", json!({"filePath":"tracked.txt","content":"isolated"})));
    f.mock.push(testkit::text("edited"));
    let result = f.print(&["--worktree","second","--resume", first["session_id"].as_str().unwrap(), "-p","next"], 0).await;
    assert_ne!(result["session_id"], first["session_id"]);
    assert_eq!(std::fs::read_to_string(f.project.join("tracked.txt")).unwrap(), "base");
    assert_eq!(std::fs::read_to_string(f.home.path().join("state/worktrees/test project-second/tracked.txt")).unwrap(), "isolated");
}

fn task_request() -> testkit::Script {
    testkit::call("spawn","task",json!({"description":"edit separately","prompt":"child-write","subagent_type":"general","isolation":"worktree"}))
}

#[tokio::test]
async fn background_worktree_is_in_the_receipt_before_verification() {
    let f = Fixture::new().await;
    f.repo();
    f.mock.respond_with(|body| {
        let users = testkit::user_texts(body);
        let has_tool = body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool");
        if users[0].contains("child-write") && !has_tool {
            testkit::call("edit1", "write", json!({"filePath":"new.txt","content":"independent"}))
        } else if has_tool { testkit::text("ok") } else { task_request() }
    });
    let mut c = f.rpc();
    c.ok(json!({"type":"goal.start","verify":"test ! -e new.txt","max_turns":2})).await;
    let result = c.settled().await;
    assert_eq!(result["status"], "verified", "{result}");
    assert_eq!(result["subagents"], 1);
    assert_eq!(result["requests"], f.mock.requests().len());
    assert!(!f.project.join("new.txt").exists());
    let w = &result["worktrees"][0];
    assert_eq!(w["files"], json!(["new.txt"]));
    let path = PathBuf::from(w["path"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(path.join("new.txt")).unwrap(), "independent");
    let view = c.ok(json!({"type":"agent.list"})).await;
    assert_eq!(view["agents"][0]["status"], "done");
    let answer = c.ok(json!({"type":"agent.result","agent_id":"a1"})).await;
    assert_eq!(answer["agent"]["worktree"]["branch"], w["branch"]);
    assert!(answer["result"].as_str().unwrap().contains("new.txt"));
    let diff = c.ok(json!({"type":"agent.diff","agent_id":"a1"})).await;
    assert!(diff["diff"].as_str().unwrap().contains("+independent"));
    assert_eq!(diff["truncated"], false);
    let staged = std::process::Command::new("git").current_dir(path).args(["diff","--cached","--name-only"]).output().unwrap();
    assert!(staged.status.success() && staged.stdout.is_empty());
    assert!(f.mock.requests().iter().any(|r| testkit::user_texts(r).iter().any(|t| t.contains("<task-notification>"))));
    c.close().await;
}

#[tokio::test]
async fn child_spend_cancels_parent_and_prevents_more_requests() {
    let f = Fixture::new().await;
    f.repo();
    f.mock.respond_with(|body| {
        if testkit::user_texts(body)[0].contains("child-write") {
            testkit::text_usage("child spent", 1_000_000)
        } else if body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool") {
            testkit::text("waiting")
        } else { task_request() }
    });
    let mut c = f.rpc();
    c.ok(json!({"type":"budget.set","limit_usd":0.0001})).await;
    c.ok(json!({"type":"prompt","message":"make a change"})).await;
    let result = c.settled().await;
    assert_eq!(result["status"], "budget_exceeded", "{result}");
    assert_eq!(result["worktrees"][0]["removed"], true);
    assert!(result["usage"]["input"].as_u64().unwrap() >= 1_000_000);
    let before = f.mock.requests().len();
    c.ok(json!({"type":"prompt","message":"retry"})).await;
    assert_eq!(c.settled().await["status"], "budget_exceeded");
    assert_eq!(before, f.mock.requests().len());
    c.ok(json!({"type":"budget.set","limit_usd":null})).await;
    f.mock.push(testkit::text("now allowed"));
    c.ok(json!({"type":"prompt","message":"try again"})).await;
    assert_eq!(c.settled().await["status"], "completed");
    c.close().await;
}

#[tokio::test]
async fn goal_can_be_cancelled_during_the_verifier() {
    let f = Fixture::new().await;
    f.mock.push(testkit::text("go"));
    let mut c = f.rpc();
    c.ok(json!({"type":"goal.start","verify":"sleep 30"})).await;
    loop {
        let v = c.event().await;
        if v["type"] == "auto" && v["phase"] == "check" { break; }
    }
    assert_eq!(c.ok(json!({"type":"goal.status"})).await["checking"], true);
    c.ok(json!({"type":"goal.stop"})).await;
    assert_eq!(c.settled().await["status"], "aborted");
    assert_eq!(c.ok(json!({"type":"goal.status"})).await["active"], false);
    c.close().await;
}

#[tokio::test]
async fn cron_run_and_log_only_succeed_on_actual_completion() {
    let f = Fixture::new().await;
    let state = f.home.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let job = json!({"id":"test","name":"test","schedule":{"kind":"every","secs":600},"cwd":f.project,
        "prompt":"/goal --verify false --max-turns 1","target":"new","created_by":"user","enabled":true,
        "timeout_secs":30,"created_at":"2026-01-01T00:00:00Z"});
    std::fs::write(state.join("jobs.json"), json!([job]).to_string()).unwrap();
    f.mock.push(testkit::text("I think it worked"));
    let out = f.bp().args(["cron","run","test","--json"]).output().await.unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["status"], "max_turns");
    assert_eq!(r["result"]["verification"]["exit_code"], 1);
    let log = f.bp().args(["cron","log","test","--json"]).output().await.unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&log.stdout).unwrap(), r);
}

#[tokio::test]
async fn rpc_resume_rechecks_a_saved_goal_without_repeating_the_worker_prompt() {
    let f = Fixture::new().await;
    f.mock.push(testkit::text("request"));
    let mut c = f.rpc();
    let first = c.event().await;
    c.ok(json!({"type":"goal.start","verify":"test -f ready || sleep 20","max_turns":3})).await;
    loop {
        let ev = c.event().await;
        if ev["type"] == "auto" && ev["phase"] == "check" { break; }
    }
    c.ok(json!({"type":"turn.cancel"})).await;
    assert_eq!(c.settled().await["status"], "aborted");
    c.close().await;
    std::fs::write(f.project.join("ready"), "ok").unwrap();
    let mut c = f.rpc();
    c.ok(json!({"type":"session.resume","session_id":first["session_id"]})).await;
    let state = c.ok(json!({"type":"goal.status"})).await;
    assert_eq!(state["paused"], true);
    assert_eq!(state["max_turns"], 3);
    c.ok(json!({"type":"goal.resume"})).await;
    let result = c.settled().await;
    assert_eq!(result["status"], "verified");
    assert_eq!(f.mock.requests().len(), 1);
    c.close().await;
}

#[tokio::test]
async fn rpc_can_observe_and_stop_a_background_child_without_starting_a_new_turn() {
    let f = Fixture::new().await;
    f.repo();
    f.mock.respond_with(|r| {
        if testkit::user_texts(r)[0].contains("child-write") {
            testkit::slow_text(&["working", "still working"], Duration::from_secs(15))
        } else if r["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool") {
            testkit::text("done")
        } else { task_request() }
    });
    let mut client = f.rpc();
    client.ok(json!({"type":"turn.start","message":"delegate"})).await;
    loop {
        let ev = client.event().await;
        if ev["type"] == "subagent" && ev["agent"]["activity"] == "thinking" { break; }
    }
    let agent = client.ok(json!({"type":"agent.list"})).await;
    assert_eq!(agent["agents"][0]["status"], "running");
    assert_eq!(client.ok(json!({"type":"agent.steer","agent_id":"a1","message":"new direction"})).await["steered"], true);
    assert_eq!(client.ok(json!({"type":"agent.stop","agent_id":"a1"})).await["stopping"], true);
    client.settled().await;
    let result = client.ok(json!({"type":"agent.result","agent_id":"a1"})).await;
    assert_eq!(result["agent"]["status"], "stopped");
    assert_eq!(result["agent"]["worktree"]["removed"], true);
    client.close().await;
}

#[tokio::test]
async fn cli_can_require_an_isolated_writer_even_when_the_model_asks_for_shared() {
    let f = Fixture::new().await;
    f.repo();
    f.mock.push(testkit::call("start", "task", json!({
        "description":"separate change","prompt":"work","subagent_type":"general",
        "isolation":"shared","run_in_background":false
    })));
    f.mock.push(testkit::call("w", "write", json!({"filePath":"tracked.txt","content":"child-only"})));
    f.mock.push(testkit::text("edited"));
    f.mock.push(testkit::text("review ready"));
    let report = f.print(&["--isolate-agents", "-p", "delegate"], 0).await;
    assert_eq!(report["children"][0]["status"], "done");
    let w = &report["worktrees"][0];
    assert_eq!(w["agent_id"], "a1");
    assert_eq!(w["files"], json!(["tracked.txt"]));
    assert_eq!(std::fs::read_to_string(f.project.join("tracked.txt")).unwrap(), "base");
    assert_eq!(std::fs::read_to_string(PathBuf::from(w["cwd"].as_str().unwrap()).join("tracked.txt")).unwrap(), "child-only");
}

#[tokio::test]
async fn rpc_auto_answers_questions_and_reports_when_only_the_user_can_finish() {
    let f = Fixture::new().await;
    f.mock.push(testkit::call("q", "question", json!({"questions":[{"question":"Which?", "options":[{"label":"A"},{"label":"B"}]}]})));
    f.mock.push(testkit::text(r#"{"answers":[["B"]]}"#));
    f.mock.push(testkit::text("waiting for input"));
    f.mock.push(testkit::text(r#"{"continue":false,"needs_input":true,"message":"needs user input"}"#));
    let mut c = f.rpc();
    c.ok(json!({"type":"goal.start","mode":"auto","goal":"finish it","timeout_secs":8})).await;
    let result = c.settled().await;
    assert_eq!(result["status"], "needs_input");
    assert_eq!(result["exit_code"], 5);
    assert_eq!(result["requests"], 4);
    assert!(f.mock.requests()[2].to_string().contains("Which?"));
    assert!(f.mock.requests()[2].to_string().contains("=\\\"B\\\""));
    c.close().await;
}

#[tokio::test]
async fn a_capped_run_does_not_silently_ignore_an_unpriced_reply() {
    let f = Fixture::new().await;
    f.mock.push(testkit::bare_text("no usage"));
    let receipt = f.print(&["--max-cost", "3", "-p", "try"], 4).await;
    assert_eq!(receipt["status"], "budget_unknown");
    assert_eq!(receipt["unpriced_requests"], 1);
}
