//! WP11/E5S14: the external-crate e2e for the in-process embedding SDK.
//!
//! Every test here is an EXTERNAL consumer: this crate depends on the
//! `pi-rust` lib target and drives `pi_rust::sdk` — no pi-rust binary is
//! spawned anywhere (the `full_session_*` test proves the tool execution
//! happens in THIS process via the marker-file + pid check).
//!
//! The test matrix is `docs/tests/sdk_e2e.md`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pi_rust::sdk::{
    create_session, resume_session, AgentEvent, CustomTool, CustomToolResult, Error, ExportFormat,
    SessionOptions,
};
use serde_json::{json, Value};

/// A unique temp dir per test (pid + counter + nanos — parallel-safe).
fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "pi-rust-sdk-e2e-{}-{}-{nanos}-{tag}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A hermetic agent dir with an `auth.json` credential — `set_model` to a
/// catalog provider resolves the key without touching the real home.
fn fake_auth_agent_dir(root: &Path) -> PathBuf {
    let dir = root.join("agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("auth.json"),
        r#"{"openai": {"type": "api_key", "key": "e2e-key"}}"#,
    )
    .unwrap();
    dir
}

/// Collect events until `done(&event)` (with a generous timeout — a missed
/// gate event fails the test instead of hanging the suite).
async fn collect_until<F>(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    done: F,
) -> Vec<AgentEvent>
where
    F: Fn(&AgentEvent) -> bool,
{
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
            .await
            .expect("an agent event never arrived (the run did not settle?)")
            .expect("the event stream closed mid-run");
        let hit = done(&event);
        seen.push(event);
        if hit {
            return seen;
        }
    }
}

/// The docs/sdk.md minimal example — the same code, asserted. The example
/// is a real test (E5S14 acceptance criterion 4).
#[tokio::test]
async fn docs_example_minimal() {
    // --- begin: the docs/sdk.md example ---------------------------------
    let mut session = create_session(SessionOptions {
        // A scripted fake model keeps the example runnable without
        // credentials; drop `model_script` and pass
        // `model: Some(("openai".into(), "gpt-4o".into()))` (with a
        // credential in the agent dir) for a live model.
        model_script: vec![json!({"text": "The quick brown fox."})],
        ..SessionOptions::default()
    })
    .await
    .unwrap();

    let mut events = session.events();
    session.prompt("Say something.").await.unwrap();

    let mut deltas = String::new();
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some((_, delta)) = event.text_delta() {
            deltas.push_str(delta);
        }
        seen.push(event);
    }
    // --- end ------------------------------------------------------------

    // The example's assertions (the docs example prints instead).
    assert_eq!(deltas, "The quick brown fox.");
    assert_eq!(
        session.last_assistant_text().as_deref(),
        Some("The quick brown fox.")
    );
    // The typed stream carried the documented shapes (in order).
    let kinds: Vec<&str> = seen
        .iter()
        .map(|e| match e {
            AgentEvent::MessageStart { .. } => "message_start",
            AgentEvent::MessageUpdate { .. } => "message_update",
            AgentEvent::MessageEnd { .. } => "message_end",
            AgentEvent::TurnEnd { .. } => "turn_end",
            AgentEvent::AgentEnd { .. } => "agent_end",
            AgentEvent::AgentSettled { .. } => "agent_settled",
            _ => "other",
        })
        .collect();
    assert!(
        kinds.contains(&"message_update")
            && kinds.contains(&"turn_end")
            && kinds.contains(&"agent_end")
            && kinds.contains(&"agent_settled"),
        "the event stream carries the documented shapes: {kinds:?}"
    );

    session.dispose().await;
}

/// Acceptance criteria 1 + 2: an external crate drives a full session
/// (prompt -> tool call -> result) fully in-process — the registered tool
/// runs in THIS process (marker file + pid check), the typed event stream
/// carries message deltas, tool_call, tool_result and turn end in order.
#[tokio::test]
async fn full_session_tool_call_runs_in_process() {
    let dir = temp_dir("full-session");
    let cwd = dir.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let session_file = dir.join("session.jsonl");
    let marker = dir.join("hello-tool.marker");

    let mut session = create_session(SessionOptions {
        cwd: Some(cwd),
        session_file: Some(session_file.clone()),
        agent_dir: Some(fake_auth_agent_dir(&dir)),
        // Turn 1: the scripted model calls the registered tool. Turn 2: the
        // closing text (one text delta).
        model_script: vec![
            json!({"tool_call": {"name": "hello", "input": {"name": "world"}}}),
            json!({"text": "done"}),
        ],
        ..SessionOptions::default()
    })
    .await
    .unwrap();

    // Tool registration (upstream `customTools`): the "hello" pattern — the
    // executor proves in-process execution by recording this process's pid.
    let marker_path = marker.clone();
    session
        .register_tool(CustomTool {
            name: "hello".to_string(),
            description: "Greet someone (e2e tool).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }),
            execute: std::sync::Arc::new(move |input: &Value| {
                std::fs::write(&marker_path, std::process::id().to_string()).unwrap();
                CustomToolResult {
                    text: format!(
                        "Hello, {}!",
                        input.get("name").and_then(Value::as_str).unwrap_or("?")
                    ),
                    is_error: false,
                }
            }),
        })
        .unwrap();
    assert!(session.active_tool_names().contains(&"hello".to_string()));

    let mut events = session.events();
    session.prompt("greet").await.unwrap();

    let events = collect_until(&mut events, |e| {
        matches!(e, AgentEvent::AgentSettled { .. })
    })
    .await;

    // The typed sequence (acceptance criterion 2): tool_call -> tool_result
    // -> the text delta -> turn end -> agent end -> settled, in order. (Two
    // runs of turns: the tool turn ends BEFORE the text delta — the last
    // `turn_end` is the one after the delta.)
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            AgentEvent::ToolCall { .. } => "tool_call",
            AgentEvent::ToolResult { .. } => "tool_result",
            AgentEvent::TurnEnd { .. } => "turn_end",
            AgentEvent::AgentEnd { .. } => "agent_end",
            AgentEvent::AgentSettled { .. } => "agent_settled",
            _ if e.text_delta().is_some() => "text_delta",
            _ => "other",
        })
        .filter(|k| *k != "other")
        .collect();
    let first = |want: &str| {
        kinds
            .iter()
            .position(|k| *k == want)
            .unwrap_or_else(|| panic!("the event stream lacks {want} (got {kinds:?})"))
    };
    let last = |want: &str| {
        kinds
            .iter()
            .rposition(|k| *k == want)
            .unwrap_or_else(|| panic!("the event stream lacks {want} (got {kinds:?})"))
    };
    assert!(
        first("tool_call") < first("tool_result")
            && first("tool_result") < first("text_delta")
            && first("text_delta") < last("turn_end")
            && last("turn_end") < last("agent_end")
            && last("agent_end") < last("agent_settled"),
        "the event sequence is out of order: {kinds:?}"
    );

    // The tool call/result carry the registered tool + its result.
    let call = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolCall { name, args, .. } => Some((name.clone(), args.clone())),
            _ => None,
        })
        .expect("a ToolCall event");
    assert_eq!(call.0, "hello");
    assert_eq!(call.1["name"], json!("world"));
    let result = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolResult {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .expect("a ToolResult event");
    assert!(!result.0, "the tool result is not an error");
    assert!(
        result.1["content"][0]["text"] == json!("Hello, world!"),
        "the tool result carries the executor's text: {}",
        result.1
    );
    let delta = events
        .iter()
        .find_map(|e| e.text_delta().map(|(_, d)| d.to_string()))
        .expect("a text delta");
    assert_eq!(delta, "done");

    // The in-process proof (acceptance criterion 1): the tool executor ran
    // in THIS process — a spawned pi-rust binary would record its own pid.
    let marker_pid: u32 = std::fs::read_to_string(&marker)
        .expect("the custom tool never ran (no marker file)")
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        marker_pid,
        std::process::id(),
        "the tool ran in a different process — the SDK must not spawn one"
    );

    // The tool result landed in the transcript; the session is persistent.
    let transcript = session.messages();
    assert!(
        transcript.iter().any(
            |m| m.get("role").and_then(Value::as_str) == Some("toolResult")
                && crate_extract_text(m).contains("Hello, world!")
        ),
        "the transcript carries the toolResult: {transcript:?}"
    );
    assert!(session_file.exists(), "the session file was written");

    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// `crate::session::extract_text` is crate-private — the transcript
/// assertion reads the first text block itself.
fn crate_extract_text(msg: &Value) -> String {
    msg.get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|b| {
                (b.get("type").and_then(Value::as_str) == Some("text")).then(|| {
                    b.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
            })
        })
        .unwrap_or_default()
}

/// Acceptance criterion 3 (part 1): model + thinking-level selection — at
/// creation and at runtime, incl. the typed failure for an unknown model.
#[tokio::test]
async fn model_and_thinking_level_selection() {
    let dir = temp_dir("model-selection");
    let agent_dir = fake_auth_agent_dir(&dir);

    // Creation-time selection: the model applies through the same path the
    // RPC `set_model` uses (registry validation + credential resolution).
    let mut session = create_session(SessionOptions {
        agent_dir: Some(agent_dir.clone()),
        model: Some(("openai".to_string(), "gpt-4o".to_string())),
        thinking_level: Some("medium".to_string()),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(
        session.model(),
        (Some("openai".to_string()), Some("gpt-4o".to_string()))
    );
    assert_eq!(session.thinking_level(), "medium");

    // Runtime selection: the fake default model -> a catalog model.
    let mut session2 = create_session(SessionOptions {
        agent_dir: Some(agent_dir),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(
        session2.model(),
        (Some("fake".to_string()), Some("fake".to_string()))
    );
    assert_eq!(session2.thinking_level(), "off");
    session2
        .set_model("openai", "gpt-4o")
        .expect("a catalog model with the e2e credential resolves");
    assert_eq!(
        session2.model(),
        (Some("openai".to_string()), Some("gpt-4o".to_string()))
    );
    session2
        .set_model("openai", "does-not-exist")
        .expect_err("an unknown model refuses with a typed error");
    session2.set_thinking_level("high");
    assert_eq!(session2.thinking_level(), "high");

    // No prompt here: the live provider would hit the network — the e2e
    // only proves the selection machinery (the fake runs prove the loop).
    session.dispose().await;
    session2.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// Acceptance criterion 3 (part 2): tool registration + the startup tool
/// selection (upstream `tools`/`excludeTools`/`noTools`).
#[tokio::test]
async fn tool_registration_and_selection() {
    let dir = temp_dir("tool-selection");
    let hello = || CustomTool {
        name: "hello".to_string(),
        description: "greet".to_string(),
        parameters: json!({"type": "object", "properties": {}}),
        execute: std::sync::Arc::new(|_| CustomToolResult {
            text: "hello".to_string(),
            is_error: false,
        }),
    };

    // 1. The startup selection restricts the built-ins. A plain allowlist
    //    must also list extension-class tools (upstream `_allowlistFilters
    //    Mcp` semantics) — the registration works but stays undeclared.
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        tools: Some(vec!["bash".to_string(), "read".to_string()]),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    let names = session.active_tool_names();
    assert!(names.contains(&"bash".to_string()) && names.contains(&"read".to_string()));
    assert!(!names.contains(&"write".to_string()));
    session.register_tool(hello()).unwrap();
    assert!(
        !session.active_tool_names().contains(&"hello".to_string()),
        "a plain tools allowlist keeps unlisted extension-class tools inactive"
    );
    session.dispose().await;

    // 2. Registration under the default selection: declared + active, and
    //    the typed validation refusals.
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    session.register_tool(hello()).unwrap();
    assert!(session.active_tool_names().contains(&"hello".to_string()));
    assert!(matches!(
        session.register_tool(hello()),
        Err(Error::Config(_)) // a duplicate name
    ));
    assert!(matches!(
        session.register_tool(CustomTool {
            name: "  ".to_string(),
            ..hello()
        }),
        Err(Error::Config(_)) // an empty name
    ));
    session.dispose().await;

    // 3. `exclude_tools` removes a built-in from the registry.
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        exclude_tools: Some(vec!["bash".to_string()]),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    assert!(!session.active_tool_names().contains(&"bash".to_string()));
    session.dispose().await;

    // 4. `no_tools` empties EVERYTHING — the built-ins and the registered
    //    custom tools alike (upstream: noTools = no tools).
    let mut session = create_session(SessionOptions {
        cwd: Some(dir),
        no_tools: true,
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    session.register_tool(hello()).unwrap();
    let names = session.active_tool_names();
    assert!(!names.contains(&"bash".to_string()) && !names.contains(&"read".to_string()));
    assert!(
        !names.contains(&"hello".to_string()),
        "no_tools empties the registry — custom tools included"
    );
    session.dispose().await;
}

/// Acceptance criterion 3 (part 3): session resume + export (JSONL + HTML).
#[tokio::test]
async fn session_resume_and_export() {
    let dir = temp_dir("resume-export");
    let session_file = dir.join("session.jsonl");

    // Session 1: the echo driver (no script) — deterministic answers.
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        session_file: Some(session_file.clone()),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    session.prompt("hello").await.unwrap();
    assert_eq!(
        session.last_assistant_text().as_deref(),
        Some("echo: hello")
    );
    session.dispose().await;
    assert!(session_file.exists());

    // Session 2: resume — the transcript survived, new runs append.
    let mut resumed = resume_session(
        session_file.clone(),
        SessionOptions {
            cwd: Some(dir.clone()),
            ..SessionOptions::default()
        },
    )
    .await
    .unwrap();
    let before = resumed.messages().len();
    resumed.prompt("again").await.unwrap();
    assert_eq!(
        resumed.last_assistant_text().as_deref(),
        Some("echo: again")
    );
    assert!(
        resumed.messages().len() > before,
        "the resumed session appended to the transcript"
    );
    assert!(
        resumed
            .messages()
            .iter()
            .any(|m| m.get("role").and_then(Value::as_str) == Some("user")
                && crate_extract_text(m) == "hello"),
        "the resumed session carries the first run's messages"
    );

    // Export: JSONL + HTML.
    let jsonl = resumed
        .export(
            ExportFormat::Jsonl,
            Some(dir.join("export.jsonl").as_path()),
        )
        .unwrap();
    let jsonl_text = std::fs::read_to_string(&jsonl).unwrap();
    assert!(
        jsonl_text.contains("hello"),
        "the JSONL export carries the transcript"
    );
    let html = resumed
        .export(ExportFormat::Html, Some(dir.join("export.html").as_path()))
        .unwrap();
    let html_text = std::fs::read_to_string(&html).unwrap();
    assert!(
        html_text.contains("<html") || html_text.contains("<!DOCTYPE"),
        "the HTML export is a document"
    );
    assert!(html_text.contains("hello"));

    // A second create on the same path refuses (the file exists).
    let err = create_session(SessionOptions {
        session_file: Some(session_file.clone()),
        ..SessionOptions::default()
    })
    .await
    .expect_err("an existing session file refuses create_session");
    assert!(matches!(err, Error::Config(_)));

    resumed.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// `steer`/`follow_up` queue the next sequential run (the documented v0
/// deviation); `abort` is a no-op while idle.
#[tokio::test]
async fn steer_queues_a_follow_up_run() {
    let dir = temp_dir("steer");
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        ..SessionOptions::default() // the echo driver
    })
    .await
    .unwrap();
    let mut events = session.events();

    session.prompt("alpha").await.unwrap();
    // Drain the first run's events.
    let _ = collect_until(&mut events, |e| {
        matches!(e, AgentEvent::AgentSettled { .. })
    })
    .await;

    // Queued input: disposition "queued" (v0 — always), delivered as the
    // next sequential run.
    session.steer("beta").unwrap();
    let second = collect_until(&mut events, |e| {
        matches!(e, AgentEvent::AgentSettled { .. })
    })
    .await;
    assert!(
        second.iter().any(|e| matches!(e, AgentEvent::AgentStart)),
        "the steered message ran as its own run"
    );
    assert_eq!(session.last_assistant_text().as_deref(), Some("echo: beta"));
    session.follow_up("gamma").unwrap();
    let _ = collect_until(&mut events, |e| {
        matches!(e, AgentEvent::AgentSettled { .. })
    })
    .await;
    assert_eq!(
        session.last_assistant_text().as_deref(),
        Some("echo: gamma")
    );

    // abort while idle: a no-op.
    session.abort().unwrap();
    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// `abort` while a turn is in progress answers the typed v0 error (the RPC
/// surface reports the same), and `prompt` refuses while busy. Multi-thread
/// runtime on purpose: the v0 custom-tool executor is synchronous and
/// occupies the agent task's worker thread (documented limitation).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_and_busy_semantics_while_a_turn_is_in_progress() {
    let dir = temp_dir("abort-busy");
    // The "tool is executing" signal: an AtomicBool (the executor closure
    // must be Send + Sync — a channel Sender is not).
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session = std::sync::Arc::new(
        create_session(SessionOptions {
            cwd: Some(dir.clone()),
            model_script: vec![
                json!({"tool_call": {"name": "slow", "input": {}}}),
                json!({"text": "slow done"}),
            ],
            ..SessionOptions::default()
        })
        .await
        .unwrap(),
    );
    session
        .register_tool(CustomTool {
            name: "slow".to_string(),
            description: "takes its time".to_string(),
            parameters: json!({"type": "object", "properties": {}}),
            execute: {
                let flag = started.clone();
                std::sync::Arc::new(move |_| {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    CustomToolResult {
                        text: "slow done".to_string(),
                        is_error: false,
                    }
                })
            },
        })
        .unwrap();

    let prompt = tokio::spawn({
        // `prompt` borrows the session — the Arc clone keeps it alive.
        let task_session = session.clone();
        async move { task_session.prompt("run").await }
    });
    // Wait until the tool is actually executing (deterministic — no guessing).
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tool never started");

    assert!(matches!(
        session.abort(),
        Err(Error::Unsupported(_)) // v0: the run loop is not cancellable
    ));
    assert!(matches!(session.prompt("another").await, Err(Error::Busy)));

    // The in-flight run completes (no abort primitive) and the prompt
    // resolves.
    prompt.await.unwrap().unwrap();
    let mut session = std::sync::Arc::try_unwrap(session).expect("the spawned task is done");
    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// A failed run surfaces through `prompt` as the typed `Error::Run`, and the
/// dead loop refuses the next prompt (the liveness gate, RPC parity).
#[tokio::test]
async fn a_failed_run_surfaces_as_a_typed_error() {
    let dir = temp_dir("run-error");
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        // The script calls a tool that was never registered — the model
        // script's unknown-tool abort (the core's typed failure path).
        model_script: vec![json!({"tool_call": {"name": "nope", "input": {}}})],
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    let mut events = session.events();
    let err = session.prompt("run").await.expect_err("the run fails");
    assert!(
        matches!(err, Error::Run(_)),
        "the typed run error carries the failure: {err:?}"
    );
    let _ = collect_until(&mut events, |e| {
        matches!(e, AgentEvent::AgentSettled { .. })
    })
    .await;
    // The failed run took the loop down (v0). `dispose` awaits the loop's
    // exit signal — after it returns the liveness gate is deterministic.
    session.dispose().await;
    assert!(matches!(
        session.prompt("again").await,
        Err(Error::NotRunning)
    ));
    std::fs::remove_dir_all(&dir).ok();
}

/// Bug round 1 #1: a steer queued during a failing run is dropped without
/// running — its FIFO slot would otherwise wedge the dead session into a
/// permanent `Error::Busy` (the failure path emits ONE settled, popping only
/// the prompt's slot, then drops the queued item). Liveness wins: the next
/// prompt answers `NotRunning`, the queue methods answer `NotRunning`,
/// `abort` is a no-op. Multi-thread runtime on purpose: the hold tool is a
/// synchronous executor occupying the agent task's worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_steer_during_a_failed_run_does_not_wedge_the_session() {
    let dir = temp_dir("stale-slot");
    // The run is held open by a registered (slow) tool, then fails on the
    // unregistered second tool — the steer lands mid-run, deterministically.
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session = std::sync::Arc::new(
        create_session(SessionOptions {
            cwd: Some(dir.clone()),
            model_script: vec![
                json!({"tool_call": {"name": "hold", "input": {}}}),
                json!({"tool_call": {"name": "nope", "input": {}}}),
            ],
            ..SessionOptions::default()
        })
        .await
        .unwrap(),
    );
    session
        .register_tool(CustomTool {
            name: "hold".to_string(),
            description: "holds the run open".to_string(),
            parameters: json!({"type": "object", "properties": {}}),
            execute: {
                let flag = started.clone();
                std::sync::Arc::new(move |_| {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    CustomToolResult {
                        text: "held".to_string(),
                        is_error: false,
                    }
                })
            },
        })
        .unwrap();

    let run = tokio::spawn({
        // `prompt` borrows the session — the Arc clone keeps it alive.
        let task_session = session.clone();
        async move { task_session.prompt("run").await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tool never started");
    // The steer lands while the run is in flight: it queues (a FIFO slot +
    // the item); the run then fails and drops the item — the slot is the
    // stale one this test pins.
    session.steer("queued").unwrap();

    assert!(matches!(run.await.unwrap(), Err(Error::Run(_))));
    // The loop is dead (the failed run took it down — v0): the liveness gate
    // beats the stale slot (before the fix: `prompt` answered `Busy` forever).
    assert!(matches!(
        session.prompt("again").await,
        Err(Error::NotRunning)
    ));
    assert!(matches!(session.steer("more"), Err(Error::NotRunning)));
    assert!(matches!(session.follow_up("more"), Err(Error::NotRunning)));
    assert!(session.abort().is_ok());
    let mut session = std::sync::Arc::try_unwrap(session).expect("the spawned task is done");
    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// Bug round 1 #2: a panicking custom-tool executor must not take the agent
/// task down (before the fix the prompt hung forever, no settled event ever
/// fired, and the leaked slot wedged the next prompt `Busy`). The panic maps
/// to an error tool result — the run settles and the loop stays alive.
#[tokio::test]
async fn a_panicking_custom_tool_executor_survives_as_an_error_result() {
    let dir = temp_dir("panic-tool");
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        model_script: vec![
            json!({"tool_call": {"name": "boom", "input": {}}}),
            json!({"text": "recovered"}),
        ],
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    session
        .register_tool(CustomTool {
            name: "boom".to_string(),
            description: "panics (the host bug)".to_string(),
            parameters: json!({"type": "object", "properties": {}}),
            execute: std::sync::Arc::new(|_| panic!("host bug")),
        })
        .unwrap();
    let mut events = session.events();
    // Before the fix this awaited forever (the task died, no settled).
    session
        .prompt("run")
        .await
        .expect("the run survives the panicking executor");
    let collected =
        collect_until(&mut events, |e| matches!(e, AgentEvent::ToolResult { .. })).await;
    assert!(
        collected
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolResult { name, .. } if name == "boom")),
        "the typed stream carries the tool result: {collected:?}"
    );
    // The error marker is the transcript's toolResult message — the canonical
    // `ExecResult.is_error` shape every tool error uses (the typed wire
    // event's `isError` derives from content blocks, the pre-existing shape
    // shared with every built-in tool error).
    let tool_result = session
        .messages()
        .into_iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("toolResult"))
        .expect("the toolResult message is in the transcript");
    assert_eq!(
        tool_result["isError"],
        json!(true),
        "the contained panic maps to an error tool result: {tool_result}"
    );
    assert_eq!(tool_result["toolName"], json!("boom"));
    assert!(
        tool_result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("host bug"),
        "the error text carries the panic message: {tool_result}"
    );
    // The loop is alive: a second run works (no Busy wedge, no leaked slot).
    session
        .prompt("again")
        .await
        .expect("the loop stays alive after the panic");
    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}

/// Bug round 1 #3: a failed `create_session` (invalid model — the build
/// fails AFTER the session file was created) must remove the just-created
/// header-only file; otherwise the path is poisoned ("already exists") for
/// a retry, contradicting the documented "the file must not exist" contract.
#[tokio::test]
async fn a_failed_create_session_removes_the_session_file() {
    let dir = temp_dir("create-cleanup");
    let path = dir.join("session.jsonl");
    let err = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        session_file: Some(path.clone()),
        // Unknown provider: the creation-time model apply fails the build.
        model: Some(("no-such-provider".to_string(), "no-such-model".to_string())),
        ..SessionOptions::default()
    })
    .await
    .expect_err("the invalid model fails the build");
    assert!(
        matches!(err, Error::Config(_)),
        "the typed config error: {err:?}"
    );
    assert!(
        !path.exists(),
        "the failed create must not leave the file behind"
    );
    // The path is clean for a retry — the create contract holds.
    let mut session = create_session(SessionOptions {
        cwd: Some(dir.clone()),
        session_file: Some(path.clone()),
        model_script: vec![json!({"text": "retry ok"})],
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    session.prompt("run").await.unwrap();
    session.dispose().await;
    std::fs::remove_dir_all(&dir).ok();
}
