//! The loop against a scripted server: steer, queue, preempt, retry, abort.

use crate::agent::{Agent, AgentSetup, RetryPolicy};
use crate::inbox::PendingInput;
use crate::testkit::Step;
use crate::testkit::{self, call, slow_text, status, text, text_usage, user_texts, Mock};
use crate::tool::{RunEnv, Tool, ToolCtx, ToolOutput, ToolRegistry};
use async_trait::async_trait;
use bp_types::{AgentEvent, Delta, TurnEndReason};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

struct Sleepy(u64);

#[async_trait]
impl Tool for Sleepy {
    fn name(&self) -> &str {
        "sleepy"
    }
    fn description(&self) -> String {
        "sleeps".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(self.0)) => ToolOutput::ok("slept"),
            _ = ctx.cancel.cancelled() => ToolOutput::err("Operation aborted"),
        }
    }
}

async fn agent(mock: &Mock, tools: ToolRegistry) -> Agent {
    let url = mock.serve().await;
    Agent::new(AgentSetup {
        model: testkit::model(&url),
        thinking: None,
        cwd: std::env::temp_dir(),
        system: "sys".into(),
        tools,
        hooks: vec![],
        session: None,
        messages: vec![],
        env: Arc::new(RunEnv::default()),
        instant_interrupt: true,
        retry: RetryPolicy {
            max_attempts: 3,
            base: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
        },
        client: reqwest::Client::new(),
        compaction: Default::default(),
        small_model: None,
        message_ids: vec![],
        snapshots: None,
        title_prompt: None,
    })
}

fn sleepy(ms: u64) -> ToolRegistry {
    let mut r = ToolRegistry::new();
    r.add(Arc::new(Sleepy(ms)));
    r
}

#[tokio::test]
async fn plain_turn() {
    let m = Mock::default();
    m.push(text("hello"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let out = a.run_turn(PendingInput::new("hi")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(out.steps, 1);
    assert_eq!(a.messages.last().unwrap().text(), "hello");
    assert_eq!(user_texts(&m.requests()[0]), ["hi"]);
}

#[tokio::test]
async fn tool_round_trip_echoes_reasoning() {
    let m = Mock::default();
    m.push(call("c1", "sleepy", json!({})));
    m.push(text("done"));
    let mut a = agent(&m, sleepy(1)).await;
    let out = a.run_turn(PendingInput::new("go")).await;
    assert_eq!(out.steps, 2);
    let second = &m.requests()[1];
    let msgs = second["messages"].as_array().unwrap();
    let asst = msgs.iter().find(|x| x["role"] == "assistant").unwrap();
    assert_eq!(asst["reasoning_content"], "thinking");
    let tool = msgs.iter().find(|x| x["role"] == "tool").unwrap();
    assert_eq!(tool["content"], "slept");
}

#[tokio::test]
async fn steer_preempts_a_streaming_answer() {
    let m = Mock::default();
    m.push(slow_text(
        &["a", "b", "c", "d", "e", "f"],
        Duration::from_millis(150),
    ));
    m.push(text("redirected"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let h = a.handle();
    let mut rx = h.subscribe();
    tokio::spawn(async move {
        // Wait for the first streamed token, then steer.
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::MessageUpdate { .. }) {
                h.steer(PendingInput::new("stop, do X instead"));
                break;
            }
        }
    });
    let t0 = std::time::Instant::now();
    let out = a.run_turn(PendingInput::new("first")).await;
    assert!(
        t0.elapsed() < Duration::from_millis(700),
        "preempted early: {:?}",
        t0.elapsed()
    );
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(a.messages.last().unwrap().text(), "redirected");
    let reqs = m.requests();
    assert_eq!(reqs.len(), 2);
    // The discarded partial answer is not in the context.
    assert_eq!(user_texts(&reqs[1]), ["first", "stop, do X instead"]);
    assert!(reqs[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["role"] != "assistant"));
}

#[tokio::test]
async fn steer_during_a_tool_waits_for_it_then_enters() {
    let m = Mock::default();
    m.push(call("c1", "sleepy", json!({})));
    m.push(text("after"));
    let mut a = agent(&m, sleepy(300)).await;
    let h = a.handle();
    let mut rx = h.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::ToolExecutionStart { .. }) {
                h.steer(PendingInput::new("also check Y"));
                break;
            }
        }
    });
    let out = a.run_turn(PendingInput::new("go")).await;
    assert_eq!(out.steps, 2);
    let reqs = m.requests();
    let msgs = reqs[1]["messages"].as_array().unwrap();
    // The tool finished; its result precedes the steered message.
    let tool_pos = msgs.iter().position(|x| x["role"] == "tool").unwrap();
    assert_eq!(msgs[tool_pos]["content"], "slept");
    let steer_pos = msgs
        .iter()
        .position(|x| x["role"] == "user" && x["content"] == "also check Y")
        .unwrap();
    assert!(steer_pos > tool_pos);
}

/// Only waits (as `task_result` does): a steer ends the wait.
struct Waiter;

#[async_trait]
impl Tool for Waiter {
    fn name(&self) -> &str {
        "waiter"
    }
    fn description(&self) -> String {
        "waits".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(30)) => ToolOutput::ok("waited it out"),
            _ = ctx.steered.cancelled() => ToolOutput::ok("stopped waiting"),
        }
    }
}

#[tokio::test]
async fn steer_ends_a_tool_that_only_waits() {
    let m = Mock::default();
    m.push(call("c1", "waiter", json!({})));
    m.push(text("after"));
    let mut tools = ToolRegistry::new();
    tools.add(Arc::new(Waiter));
    let mut a = agent(&m, tools).await;
    let h = a.handle();
    let mut rx = h.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::ToolExecutionStart { .. }) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                h.steer(PendingInput::new("what's going on?"));
                break;
            }
        }
    });
    let out = tokio::time::timeout(Duration::from_secs(5), a.run_turn(PendingInput::new("go")))
        .await
        .expect("the steer did not end the wait");
    assert_eq!(out.steps, 2);
    let reqs = m.requests();
    let msgs = reqs[1]["messages"].as_array().unwrap();
    let tool_pos = msgs.iter().position(|x| x["role"] == "tool").unwrap();
    assert_eq!(msgs[tool_pos]["content"], "stopped waiting");
    let steer_pos = msgs
        .iter()
        .position(|x| x["role"] == "user" && x["content"] == "what's going on?")
        .unwrap();
    assert!(steer_pos > tool_pos);
}

#[tokio::test]
async fn steer_during_the_final_answer_keeps_the_turn_going() {
    let m = Mock::default();
    m.push(call("c1", "sleepy", json!({})));
    m.push(slow_text(
        &["fin", "ished", "!"],
        Duration::from_millis(150),
    ));
    m.push(text("handled the late steer"));
    let mut a = agent(&m, sleepy(1)).await;
    let h = a.handle();
    let mut rx = h.subscribe();
    tokio::spawn(async move {
        let mut seen_tool = false;
        while let Ok(ev) = rx.recv().await {
            match ev {
                AgentEvent::ToolExecutionEnd { .. } => seen_tool = true,
                AgentEvent::MessageUpdate { .. } if seen_tool => {
                    h.steer(PendingInput::new("one more thing"));
                    break;
                }
                _ => {}
            }
        }
    });
    let out = a.run_turn(PendingInput::new("go")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(a.messages.last().unwrap().text(), "handled the late steer");
    assert_eq!(
        user_texts(m.requests().last().unwrap()),
        ["go", "one more thing"]
    );
}

#[tokio::test]
async fn queued_input_runs_as_the_next_turn() {
    let m = Mock::default();
    m.push(slow_text(&["one"], Duration::from_millis(100)));
    m.push(text("two"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let h = a.handle();
    h.queue(PendingInput::new("then this"));
    let mut turns = 0;
    let mut rx = h.subscribe();
    let counter = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let AgentEvent::TurnEnd { .. } = ev {
                turns += 1;
                if turns == 2 {
                    break;
                }
            }
        }
        turns
    });
    a.run_until_idle(PendingInput::new("first")).await;
    assert_eq!(counter.await.unwrap(), 2);
    let reqs = m.requests();
    assert_eq!(user_texts(&reqs[0]), ["first"]);
    assert_eq!(user_texts(&reqs[1]), ["first", "then this"]);
}

#[tokio::test]
async fn retries_server_errors_then_succeeds() {
    let m = Mock::default();
    m.push(status(503, r#"{"error":{"message":"busy"}}"#));
    m.push(status(429, r#"{"error":{"message":"slow down"}}"#));
    m.push(text("ok"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let out = a.run_turn(PendingInput::new("hi")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(m.requests().len(), 3);
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let m = Mock::default();
    m.push(status(400, r#"{"error":{"message":"bad request"}}"#));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let out = a.run_turn(PendingInput::new("hi")).await;
    assert_eq!(out.reason, TurnEndReason::Error);
    assert_eq!(m.requests().len(), 1);
}

#[tokio::test]
async fn abort_stops_a_running_tool() {
    let m = Mock::default();
    m.push(call("c1", "sleepy", json!({})));
    let mut a = agent(&m, sleepy(5000)).await;
    let h = a.handle();
    let mut rx = h.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::ToolExecutionStart { .. }) {
                h.abort();
                break;
            }
        }
    });
    let t0 = std::time::Instant::now();
    let out = a.run_turn(PendingInput::new("go")).await;
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(out.reason, TurnEndReason::Aborted);
    // History stays valid: the call has its (aborted) result.
    let last = a.messages.last().unwrap();
    assert_eq!(last.text(), "Operation aborted");
}

#[tokio::test]
async fn unknown_tool_names_are_reported_to_the_model() {
    let m = Mock::default();
    m.push(call("c1", "nope", json!({})));
    m.push(text("ok"));
    let mut a = agent(&m, sleepy(1)).await;
    a.run_turn(PendingInput::new("go")).await;
    let msgs = m.requests()[1]["messages"].as_array().unwrap().clone();
    let tool = msgs.iter().find(|x| x["role"] == "tool").unwrap();
    let t = tool["content"].as_str().unwrap();
    assert!(
        t.contains("Unknown tool `invalid`") || t.contains("nope"),
        "{t}"
    );
}

struct Panicker;

#[async_trait]
impl Tool for Panicker {
    fn name(&self) -> &str {
        "boom"
    }
    fn description(&self) -> String {
        "panics".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        panic!("index out of bounds")
    }
}

#[tokio::test]
async fn a_panicking_tool_fails_its_call_not_the_turn() {
    let m = Mock::default();
    m.push(call("c1", "boom", json!({})));
    m.push(text("recovered"));
    let mut reg = ToolRegistry::new();
    reg.add(Arc::new(Panicker));
    let mut a = agent(&m, reg).await;
    let out = a.run_turn(PendingInput::new("go")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    let msgs = m.requests()[1]["messages"].as_array().unwrap().clone();
    let t = msgs.iter().find(|x| x["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        t.contains("failed internally") && t.contains("index out of bounds"),
        "{t}"
    );
}

fn small_context(a: &mut Agent, context: u64) {
    a.model.info.context = context;
    a.model.info.max_output = 1000;
    a.compaction.reserved = Some(100);
}

#[tokio::test]
async fn threshold_compaction_summarizes_and_keeps_a_tail() {
    let m = Mock::default();
    m.push(text_usage(&"a".repeat(9000), 1100));
    m.push(text("## Objective\n- the summary"));
    m.push(text("after compaction"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    small_context(&mut a, 1200);
    a.run_turn(PendingInput::new("first question")).await;
    a.run_turn(PendingInput::new("second question")).await;
    let reqs = m.requests();
    assert_eq!(reqs.len(), 3, "answer, summary, answer");
    // The summary request: the conversation as the loop sent it (same
    // system prompt, so the cached prefix), the request for it appended.
    let sum = &reqs[1];
    assert_eq!(
        sum["messages"][0], reqs[0]["messages"][0],
        "same system prompt"
    );
    let texts = user_texts(sum);
    assert_eq!(texts[0], "first question");
    assert!(
        texts
            .last()
            .unwrap()
            .contains("[Context compaction, requested by bp")
            && texts.last().unwrap().contains("## Objective"),
        "{texts:?}"
    );
    assert!(testkit::is_summary_request(sum));
    // The next request starts from the summary, then the kept tail.
    let next = user_texts(&reqs[2]);
    assert!(
        next[0].contains("<summary>\n## Objective\n- the summary\n</summary>"),
        "{next:?}"
    );
    assert_eq!(next.last().unwrap(), "second question");
    assert_eq!(a.messages.last().unwrap().text(), "after compaction");
}

/// 21 pictures attached in one go: the window is far from full, but every
/// request would carry them all again.
fn many_images(dir: &std::path::Path) -> PendingInput {
    let mut p = PendingInput::new("look at these");
    for i in 0..=crate::compact::IMAGE_BUDGET_COUNT {
        let f = dir.join(format!("shot{i}.png"));
        std::fs::write(&f, b"png").unwrap();
        p.images
            .push((f.to_str().unwrap().into(), "image/png".into()));
    }
    p
}

#[tokio::test]
async fn images_past_the_budget_compact_before_the_next_request() {
    let t = tempfile::tempdir().unwrap();
    let m = Mock::default();
    m.push(text("seen"));
    m.push(text("## Objective\n- the summary"));
    m.push(text("after compaction"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.model.info.vision = true;
    a.run_turn(many_images(t.path())).await;
    a.run_turn(PendingInput::new("and now?")).await;
    let reqs = m.requests();
    assert_eq!(reqs.len(), 3, "answer, summary, answer");
    assert!(testkit::is_summary_request(&reqs[1]));
    let next = serde_json::to_string(&reqs[2]).unwrap();
    assert!(
        !next.contains("image_url"),
        "the pictures went with the summary"
    );
    assert_eq!(user_texts(&reqs[2]).last().unwrap(), "and now?");
}

#[tokio::test]
async fn images_a_model_cannot_see_do_not_compact() {
    let t = tempfile::tempdir().unwrap();
    let m = Mock::default();
    m.push(text("seen"));
    m.push(text("fine"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.model.info.vision = false;
    a.run_turn(many_images(t.path())).await;
    a.run_turn(PendingInput::new("and now?")).await;
    assert_eq!(m.requests().len(), 2, "sent as text, nothing to compact");
}

#[tokio::test]
async fn a_manual_compaction_after_an_interrupt_is_not_aborted() {
    let m = Mock::default();
    m.push(text(&"a".repeat(12000)));
    m.push(text("## Objective\n- the summary"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.run_turn(PendingInput::new("first question")).await;
    // Esc after the turn: the token it cancels is the last turn's.
    a.handle().abort();
    let r = a.compact("manual").await;
    assert!(r.is_ok(), "{r:?}");
    assert!(a.messages[0].text().contains("the summary"));
}

#[tokio::test]
async fn provider_overflow_compacts_and_retries_once() {
    let m = Mock::default();
    m.push(text(&"b".repeat(9000)));
    m.push(status(
        400,
        r#"{"error":{"message":"This model's maximum context length is 1000 tokens"}}"#,
    ));
    m.push(text("## Objective\n- s"));
    m.push(text("recovered"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    // Large enough that the estimate never trips the threshold first.
    a.model.info.context = 1_000_000;
    a.run_turn(PendingInput::new("q1")).await;
    // Then pretend the provider's window is small: only its error says so.
    a.model.info.context = 1200;
    a.compaction.auto = false;
    let out = a.run_turn(PendingInput::new("q2")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(a.messages.last().unwrap().text(), "recovered");
    assert_eq!(m.requests().len(), 4);
}

struct Writer(std::path::PathBuf);

#[async_trait]
impl Tool for Writer {
    fn name(&self) -> &str {
        "writer"
    }
    fn description(&self) -> String {
        "writes".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        std::fs::write(self.0.join("a.txt"), "changed").unwrap();
        std::fs::write(self.0.join("new.txt"), "new").unwrap();
        ToolOutput::ok("wrote")
    }
}

#[tokio::test]
async fn undo_restores_files_and_rewinds_the_turn_then_redo_returns() {
    let store = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(proj.path().join("a.txt"), "original").unwrap();
    let m = Mock::default();
    m.push(text("first answer"));
    m.push(call("c1", "writer", json!({})));
    m.push(text("done writing"));
    let mut reg = ToolRegistry::new();
    reg.add(Arc::new(Writer(proj.path().to_path_buf())));
    let mut a = agent(&m, reg).await;
    a.snapshots = Some(crate::snapshot::Snapshots::open(store.path(), proj.path()).unwrap());
    a.run_turn(PendingInput::new("hello")).await;
    let before_len = a.messages.len();
    a.run_turn(PendingInput::new("write something")).await;
    assert_eq!(
        std::fs::read_to_string(proj.path().join("a.txt")).unwrap(),
        "changed"
    );
    let files = a.undo().await.unwrap();
    assert_eq!(files, ["a.txt", "new.txt"]);
    assert_eq!(
        std::fs::read_to_string(proj.path().join("a.txt")).unwrap(),
        "original"
    );
    assert!(!proj.path().join("new.txt").exists());
    assert_eq!(a.messages.len(), before_len);
    assert!(a.undo().await.is_err(), "the first turn changed nothing");
    a.redo().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(proj.path().join("new.txt")).unwrap(),
        "new"
    );
    assert_eq!(a.messages.last().unwrap().text(), "done writing");
}

#[tokio::test]
async fn undo_survives_a_resume() {
    let home = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(proj.path().join("a.txt"), "original").unwrap();
    let _g = crate::session::tests_env::home(home.path());
    let m = Mock::default();
    m.push(call("c1", "writer", json!({})));
    m.push(text("done"));
    let mut reg = ToolRegistry::new();
    reg.add(Arc::new(Writer(proj.path().to_path_buf())));
    let mut a = agent(&m, reg.clone()).await;
    let sess = crate::session::SessionFile::create(proj.path(), None).unwrap();
    let path = sess.path.clone();
    a = Agent::new(AgentSetup {
        model: a.model.clone(),
        thinking: None,
        cwd: proj.path().into(),
        system: "sys".into(),
        tools: reg,
        hooks: vec![],
        session: Some(Arc::new(std::sync::Mutex::new(sess))),
        messages: vec![],
        env: Arc::new(RunEnv::default()),
        instant_interrupt: true,
        retry: RetryPolicy::default(),
        client: reqwest::Client::new(),
        compaction: Default::default(),
        small_model: None,
        message_ids: vec![],
        snapshots: Some(crate::snapshot::Snapshots::open(store.path(), proj.path()).unwrap()),
        title_prompt: None,
    });
    a.run_turn(PendingInput::new("write")).await;
    drop(a);
    // Resume: rebuild from the file, as setup does.
    let (f, entries) = crate::session::SessionFile::open(&path).unwrap();
    let br = crate::session::branch(&entries, f.leaf.as_deref());
    let (msgs, ids) = crate::session::build_context_with_ids(&br);
    let points = crate::session::undo_points(&br);
    assert_eq!(points.len(), 1);
    let mut b = Agent::new(AgentSetup {
        model: testkit::model("http://127.0.0.1:9"),
        thinking: None,
        cwd: proj.path().into(),
        system: "sys".into(),
        tools: ToolRegistry::new(),
        hooks: vec![],
        session: Some(Arc::new(std::sync::Mutex::new(f))),
        messages: msgs,
        env: Arc::new(RunEnv::default()),
        instant_interrupt: true,
        retry: RetryPolicy::default(),
        client: reqwest::Client::new(),
        compaction: Default::default(),
        small_model: None,
        message_ids: ids,
        snapshots: Some(crate::snapshot::Snapshots::open(store.path(), proj.path()).unwrap()),
        title_prompt: None,
    });
    b.load_undo(points);
    b.undo().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(proj.path().join("a.txt")).unwrap(),
        "original"
    );
    assert!(b.messages.is_empty());
    drop(b);
    // And the undo itself survives the next resume: files and conversation agree.
    let (f, entries) = crate::session::SessionFile::open(&path).unwrap();
    let br = crate::session::branch(&entries, f.leaf.as_deref());
    let (msgs, _) = crate::session::build_context_with_ids(&br);
    assert!(msgs.is_empty(), "the undone turn came back: {msgs:?}");
}

#[tokio::test]
async fn a_hundred_turns_stay_within_the_window() {
    let m = Mock::default();
    // Answers are ~1.5k tokens each with no usage, so bp's own estimate
    // drives compaction in a ~20k window.
    m.respond_with(|body| {
        if testkit::is_summary_request(body) {
            testkit::bare_text("## Objective\n- keep going")
        } else {
            testkit::bare_text(&"word ".repeat(1200))
        }
    });
    let mut a = agent(&m, ToolRegistry::new()).await;
    small_context(&mut a, 21_000);
    a.compaction.reserved = Some(1_000);
    let mut stops = 0;
    let mut peak = 0;
    for i in 0..100 {
        let out = a.run_turn(PendingInput::new(format!("turn {i}"))).await;
        if out.reason == TurnEndReason::Stop {
            stops += 1;
        }
        peak = peak.max(a.context_estimate());
    }
    assert_eq!(stops, 100);
    let summaries = m
        .requests()
        .iter()
        .filter(|r| testkit::is_summary_request(r))
        .count();
    assert!(summaries >= 5, "compacted {summaries} times");
    assert!(peak < 24_000, "peak context {peak}");
    assert!(
        a.messages.len() < 40,
        "history stays bounded: {}",
        a.messages.len()
    );
}

/// A response that streams one short reasoning phrase over and over — the
/// degeneration the loop guard is for.
fn reasoning_loop() -> crate::testkit::Script {
    let mut script = Vec::new();
    for _ in 0..2000 {
        script.push(Step::Chunk(
            json!({"choices":[{"delta":{"reasoning_content":"go. "}}]}),
        ));
    }
    script.push(Step::Chunk(
        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
    ));
    script
}

#[tokio::test]
async fn a_reasoning_loop_is_cut_and_re_sampled() {
    let m = Mock::default();
    m.push(reasoning_loop());
    m.push(reasoning_loop());
    m.push(text("escaped the loop"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let mut notices = a.handle().subscribe();
    let out = a.run_turn(PendingInput::new("do it")).await;
    assert_eq!(out.reason, TurnEndReason::Stop);
    assert_eq!(a.messages.last().unwrap().text(), "escaped the loop");
    assert_eq!(m.requests().len(), 3, "two loops cut, the third drew clear");
    let mut seen = false;
    while let Ok(ev) = notices.try_recv() {
        if matches!(ev, AgentEvent::Notice { message } if message.contains("思考循环")) {
            seen = true;
        }
    }
    assert!(seen, "a notice told the user it was cut");
}

#[tokio::test]
async fn a_loop_that_persists_waits_and_keeps_re_sampling() {
    let m = Mock::default();
    for _ in 0..5 {
        m.push(reasoning_loop());
    }
    m.push(text("out at last"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let mut events = a.handle().subscribe();
    let out = a.run_turn(PendingInput::new("do it")).await;
    assert_eq!(
        out.reason,
        TurnEndReason::Stop,
        "the turn is not given up on"
    );
    assert_eq!(a.messages.last().unwrap().text(), "out at last");
    assert_eq!(m.requests().len(), 6);
    let mut waits = 0;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, AgentEvent::RetryStart { ref error, .. } if error == "思考循环") {
            waits += 1;
        }
    }
    assert_eq!(waits, 3, "two re-samples at once, then each after a wait");
}

#[tokio::test]
async fn esc_during_a_loop_wait_stops_the_turn() {
    let m = Mock::default();
    for _ in 0..3 {
        m.push(reasoning_loop());
    }
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.retry = RetryPolicy {
        max_attempts: 3,
        base: Duration::from_secs(30),
        max_delay: Duration::from_secs(60),
    };
    let h = a.handle();
    let mut events = h.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = events.recv().await {
            if matches!(ev, AgentEvent::RetryStart { .. }) {
                h.abort();
                break;
            }
        }
    });
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        a.run_turn(PendingInput::new("do it")),
    )
    .await
    .expect("Esc cuts the wait short");
    assert_eq!(out.reason, TurnEndReason::Aborted);
    assert_eq!(m.requests().len(), 3);
}

/// The line a retry sets belongs to its wait: once the wait is over the status
/// bar must not keep saying "retrying in Ns" while the next answer streams —
/// which is what a `RetryEnd` no consumer handled left behind.
#[tokio::test]
async fn the_retry_line_goes_when_the_wait_does() {
    let m = Mock::default();
    m.push(status(500, "boom"));
    m.push(text("done"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.retry = RetryPolicy {
        max_attempts: 2,
        base: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
    };
    let mut events = a.handle().subscribe();
    let out = a.run_turn(PendingInput::new("do it")).await;
    assert_eq!(
        out.reason,
        TurnEndReason::Stop,
        "the second attempt answered"
    );
    assert_eq!(a.messages.last().unwrap().text(), "done");

    let mut waiting = false;
    let mut cleared = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            AgentEvent::RetryStart { .. } => waiting = true,
            AgentEvent::State { message: None, .. } if waiting => {
                cleared = true;
                waiting = false;
            }
            AgentEvent::MessageUpdate {
                delta: Delta::Text { .. },
                ..
            } if waiting => {
                panic!("the answer was already streaming while the retry line was still up");
            }
            _ => {}
        }
    }
    assert!(
        cleared,
        "the line the retry set was cleared before the next attempt"
    );
}

#[tokio::test]
async fn hook_injected_system_prompt_stays_byte_stable_in_sent_and_compaction() {
    use crate::hooks::{Hooks, TurnRequest};
    use bp_types::Message;
    struct McpInstrHook;
    #[async_trait]
    impl Hooks for McpInstrHook {
        async fn prepare_request(&self, req: &mut TurnRequest, _msgs: &[Message]) {
            req.system.push_str("\n<mcp_instructions>stable-tag</mcp_instructions>");
        }
    }
    let m = Mock::default();
    m.push(text("first answer"));
    m.push(text("second answer"));
    m.push(text("compacted summary"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.hooks.push(Arc::new(McpInstrHook));
    a.run_turn(PendingInput::new("x".repeat(12_000))).await;
    a.run_turn(PendingInput::new("follow up")).await;

    let sent = a.handle().sent.lock().unwrap().clone().expect("sent slot");
    assert!(
        sent.system.contains("<mcp_instructions>stable-tag</mcp_instructions>"),
        "end-of-turn Handle.sent dropped prepare_request system suffix: {}",
        sent.system
    );

    let _ = a.compact("manual").await.expect("manual compact");
    let reqs = m.requests();
    let compact_sys = reqs[2]["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        compact_sys.contains("<mcp_instructions>stable-tag</mcp_instructions>"),
        "summary_in_place dropped prepare_request system suffix: {compact_sys}"
    );
}

#[tokio::test]
async fn pre_cancelled_parent_token_aborts_turn_immediately() {
    let m = Mock::default();
    m.push(text("should not run"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    let parent = tokio_util::sync::CancellationToken::new();
    parent.cancel();
    a.handle().set_parent_cancel(parent);
    let out = a.run_until_idle(PendingInput::new("hi")).await;
    assert_eq!(out.reason, TurnEndReason::Aborted);
    assert!(m.requests().is_empty(), "pre-cancelled turn must not call model");
}

#[tokio::test]
async fn merged_pending_inputs_mark_every_client_id_done() {
    let dir = tempfile::tempdir().unwrap();
    let _g = crate::session::tests_env::home(dir.path());
    let sess = Arc::new(std::sync::Mutex::new(
        crate::session::SessionFile::create(dir.path(), None).unwrap(),
    ));
    let m = Mock::default();
    m.push(text("ok"));
    let a = agent(&m, ToolRegistry::new()).await;
    let path = sess.lock().unwrap().path.clone();
    let mut a2 = Agent::new(AgentSetup {
        model: a.model.clone(),
        thinking: None,
        cwd: dir.path().to_path_buf(),
        system: "sys".into(),
        tools: ToolRegistry::new(),
        hooks: Vec::new(),
        session: Some(sess),
        messages: Vec::new(),
        env: Arc::new(RunEnv::default()),
        instant_interrupt: false,
        retry: RetryPolicy::default(),
        client: reqwest::Client::new(),
        compaction: crate::compact::Policy::default(),
        small_model: None,
        message_ids: Vec::new(),
        snapshots: None,
        title_prompt: None,
    });
    let h = a2.handle();
    h.inbox.set_accepting_steers(false);
    let p1 = PendingInput::new("first");
    let p2 = PendingInput::new("second");
    h.steer(p1);
    h.steer(p2);
    let merged = h.inbox.next_turn_input().unwrap();
    assert_eq!(merged.merged_ids.len(), 1);
    a2.run_turn(merged).await;
    let (_, entries) = crate::session::read(&path).unwrap();
    assert!(
        crate::session::undelivered_pending(&entries).is_empty(),
        "merged client_ids must all be marked PendingDone"
    );
}

/// The system prompt of the next request after switching from the mock's
/// deepseek model to claude-opus-5-5, with `custom` as deepseek's own prompt file.
async fn system_after_switch(system: &str, custom: Option<&str>) -> String {
    let m = Mock::default();
    m.push(text("ok"));
    let mut a = agent(&m, ToolRegistry::new()).await;
    a.system = system.into();
    let mut claude = a.model.clone();
    claude.info = bp_llm::models::Registry::builtin().resolve("claude-opus-5-5").0;
    {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("BP_CONFIG_DIR", dir.path()) };
        if let Some(c) = custom {
            std::fs::create_dir(dir.path().join("prompts")).unwrap();
            std::fs::write(crate::prompt::custom_path("deepseek-v4.1-flash"), c).unwrap();
        }
        a.set_model(claude);
        unsafe { std::env::remove_var("BP_CONFIG_DIR") };
    }
    a.run_turn(PendingInput::new("hi")).await;
    m.requests()[0]["messages"][0]["content"].as_str().unwrap_or("").to_string()
}

#[tokio::test]
async fn switching_models_swaps_in_the_new_models_prompt() {
    let sys = system_after_switch("DEEPSEEK ONLY\n\n<env>here</env>", Some("DEEPSEEK ONLY\n")).await;
    let claude = bp_llm::models::Registry::builtin().resolve("claude-opus-5-5").0;
    assert!(!sys.contains("DEEPSEEK ONLY"), "{sys}");
    assert!(sys.starts_with(crate::prompt::base_prompt(&claude.prompt)), "{}", &sys[..sys.len().min(80)]);
    assert!(sys.ends_with("\n\n<env>here</env>"), "the rest of the prompt stays as it was");
}

#[tokio::test]
async fn switching_models_keeps_a_system_file_prompt() {
    let sys = system_after_switch("MY OWN SYSTEM FILE\n<env>here</env>", None).await;
    assert_eq!(sys, "MY OWN SYSTEM FILE\n<env>here</env>");
}
