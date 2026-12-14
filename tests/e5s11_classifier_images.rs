//! E5S11 e2e (WP15): the codemode `models.classify()` / `models.generateImages()`
//! seams are live — a codemode script (the fake model driving the codemode
//! tool, the e5s17 Rust-only harness) calls them, the mock endpoint is hit
//! with the upstream request shape, and the result reaches the script.
//!
//! Coverage (the task's acceptance criteria):
//! 1. `models.classify()` against the frozen catalog's flagship classifier
//!    (`typesafe/jev-latest`, the typesafe-system-one wire): the mock
//!    classifier endpoint sees the upstream request shape (`POST /systemone`,
//!    bearer auth, `{model, state, questions}` with the bool → `noul` wire
//!    mapping) and the parsed result (answers + usage) reaches the script;
//! 2. `models.generateImages()` against an `openrouter` image model (the
//!    openrouter-images wire): the mock sees the chat-completions request
//!    (`stream: false` + `modalities`) and the fixture image reaches the
//!    script in the upstream shape (`result.output` image blocks, shown with
//!    `image()`);
//! 3. `ctx.modelRegistry`'s resolution — the catalog methods list the frozen
//!    catalog's classifier/image roles at the snapshot counts (74 / 72).
//!
//! Hermetic: a local mock proxy per run (no real provider traffic), a fresh
//! agent dir with an auth.json api-key credential, the `{PROVIDER}_BASE_URL`
//! env override (the same e2e seam as the chat drivers).

use serde_json::{json, Value};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pi-rust-e5s11-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn lib_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(windows) {
        "dll"
    } else {
        "so"
    }
}

fn sha256_of(path: &Path) -> String {
    let mut h = sha2::Sha256::new();
    h.update(std::fs::read(path).unwrap());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Serialized core-ext builds: parallel tests would each spawn their own
/// `cargo build -p <pkg>` into the SHARED target dir.
static BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build the real core-extension cdylib for `pkg` and pack it into a
/// `core-ext/`-layout dir (the e5s15/e5s17 pattern) — the Rust-only
/// sidecar-skip trigger.
fn packed_ext(pkg: &str, tmp: &Path) -> PathBuf {
    let _guard = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stem = pkg.replace('-', "_");
    let candidates = || {
        ["lib", ""]
            .iter()
            .map(|pre| format!("{pre}{stem}"))
            .map(|s| {
                repo()
                    .join("target/debug")
                    .join(format!("{s}.{}", lib_ext()))
            })
            .find(|p| p.exists())
    };
    let build = || {
        let st = Command::new("cargo")
            .args(["build", "-p", pkg])
            .current_dir(repo())
            .output()
            .expect("cargo build of the core extension");
        assert!(
            st.status.success(),
            "cargo build {pkg}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    };
    build();
    let built = candidates()
        .or_else(|| {
            build();
            candidates()
        })
        .unwrap_or_else(|| panic!("{pkg} cdylib missing in target/debug after retry"));
    let dir = tmp.join("core-ext");
    std::fs::create_dir_all(&dir).unwrap();
    let packed = dir.join(format!("libpi-ext-{pkg}.{}", lib_ext()));
    std::fs::copy(&built, &packed).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [{ "name": pkg, "apiVersion": 2, "sha256": sha256_of(&packed) }] })
            .to_string(),
    )
    .unwrap();
    dir
}

/// A fake `node` that leaves a marker file — a spawned sidecar marks the run
/// (the e5s15 pattern).
fn mk_fake_node(tmp: &Path) -> PathBuf {
    let marker = tmp.join("node-was-called");
    if cfg!(windows) {
        let p = tmp.join("fake-node.bat");
        std::fs::write(
            &p,
            format!(
                "@echo off\r\n> \"{}\" echo called\r\nexit /b 1\n",
                marker.display()
            ),
        )
        .unwrap();
        p
    } else {
        let p = tmp.join("fake-node.sh");
        std::fs::write(
            &p,
            format!("#!/bin/sh\necho called > {}\nexit 1\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }
}

fn drain_pipe<R: std::io::Read + Send + 'static>(mut r: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        buf
    })
}

// ---------------------------------------------------------------------------
// The mock endpoint (the e5s13 pattern, plain-JSON only)
// ---------------------------------------------------------------------------

/// A captured request: the request line + headers (lowercased) + the parsed
/// JSON body.
#[derive(Clone)]
struct Captured {
    line: String,
    headers: Vec<String>,
    body: Value,
}

fn find_subsequence(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (0..=hay.len().saturating_sub(needle.len())).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// The mock endpoint: serves one queued JSON response, records every request.
struct MockProxy {
    base: String,
    captured: std::sync::Arc<std::sync::Mutex<Vec<Captured>>>,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl MockProxy {
    fn start(response_body: &str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (c2, h2) = (captured.clone(), hits.clone());
        let response = response_body.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            use std::io::{Read, Write};
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 65536];
            // Read until the header block + a full body are in.
            while let Ok(k) = sock.read(&mut tmp) {
                if k == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..k]);
                if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() - pos - 4 >= cl {
                        break;
                    }
                }
            }
            let head_end = find_subsequence(&buf, b"\r\n\r\n")
                .map(|p| p + 4)
                .unwrap_or(buf.len());
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
            let mut lines = head.lines();
            let line = lines.next().unwrap_or_default().to_string();
            let headers: Vec<String> = lines.map(|l| l.trim().to_lowercase()).collect();
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            c2.lock().unwrap().push(Captured {
                line,
                headers,
                body: v,
            });
            h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let out = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response.len(),
                response
            );
            let _ = sock.write_all(out.as_bytes());
            let _ = sock.flush();
            let _ = sock.shutdown(std::net::Shutdown::Write);
        });
        Self {
            base,
            captured,
            hits,
        }
    }

    fn first_request(&self) -> Captured {
        let guard = self.captured.lock().unwrap();
        assert!(!guard.is_empty(), "the mock endpoint was never hit");
        guard[0].clone()
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// The run harness (the e5s17 pattern + extra env for the mock endpoints)
// ---------------------------------------------------------------------------

/// One codemode script on a Rust-only run with extra env. Returns the
/// codemode toolResult (content blocks, isError, details) from the session
/// file. Asserts exit 0, the sidecar-skip report, and no Node spawn.
fn run_codemode(
    tmp: &Path,
    core_ext_dir: &Path,
    fake_node_path: &Path,
    code: &str,
    extra_env: &[(&str, &str)],
) -> Value {
    let _ = std::fs::remove_file(tmp.join("session.jsonl"));
    let scenario = json!({
        "user_messages": ["run the script"],
        "model_scripts": [[
            { "tool_call": { "name": "codemode", "input": { "code": code } } },
            { "text": "done" }
        ]]
    });
    let scen = tmp.join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pi-rust"));
    cmd.arg("--scenario")
        .arg(&scen)
        .arg("--session-file")
        .arg(tmp.join("session.jsonl"))
        .arg("--agent-dir")
        .arg(&agent)
        .current_dir(tmp) // the clean project dir (no TS extension anywhere)
        .env("PI_RUST_CORE_EXT_DIR", core_ext_dir)
        .env("PI_RUST_NODE", fake_node_path);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning pi-rust");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    // Drain both pipes CONCURRENTLY (the e5s17 comment — a full pipe blocks
    // the child).
    let _drain_out = drain_pipe(stdout);
    let drain_err = drain_pipe(stderr_pipe);
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pi-rust scenario hung (>120 s) — killed");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stderr = String::from_utf8_lossy(&drain_err.join().expect("stderr drain")).to_string();
    if !status.success() {
        panic!("pi-rust exited {status}\n{stderr}");
    }
    assert!(
        stderr.contains("Rust-only run (no TS extensions)"),
        "missing the sidecar-skip report: {stderr}"
    );
    assert!(
        !tmp.join("node-was-called").exists(),
        "a Node process was spawned on a Rust-only run; stderr: {stderr}"
    );
    let raw = std::fs::read_to_string(tmp.join("session.jsonl")).unwrap_or_default();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let m = v.get("message").cloned().unwrap_or(Value::Null);
        if m.get("role").and_then(Value::as_str) == Some("toolResult")
            && m.get("toolName").and_then(Value::as_str) == Some("codemode")
        {
            return m;
        }
    }
    panic!("no codemode toolResult in the session; stderr: {stderr}");
}

fn result_text(m: &Value) -> String {
    let texts: Vec<String> = m
        .get("content")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    texts.join("\n")
}

/// The JSON the script returned (the value rides the formatted result after
/// the `Script completed` header — the first `{` starts it).
fn result_json(text: &str) -> Value {
    let start = text
        .find('{')
        .unwrap_or_else(|| panic!("the script returned no JSON: {text}"));
    serde_json::from_str(&text[start..])
        .unwrap_or_else(|e| panic!("the returned JSON: {e}\n{text}"))
}

/// A 1x1 transparent PNG — the fixture image (the e5s17 fixture).
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// The auth.json credential for one provider (the test's api-key seam).
fn write_auth(agent_dir: &Path, provider: &str, key: &str) {
    std::fs::write(
        agent_dir.join("auth.json"),
        json!({ provider: { "type": "api_key", "key": key } }).to_string(),
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Acceptance 4: no `models: false` / registry-stub remnants (sidecar + core)
// ---------------------------------------------------------------------------

#[test]
fn e5s11_no_model_registry_stub_remnants() {
    // The sidecar bridge carries no registry reference (the core owns the
    // model surface); api.mjs exports no stub object.
    let bridge = std::fs::read_to_string(repo().join("sidecar/bridge.mjs")).unwrap();
    assert!(
        !bridge.contains("modelRegistryStub"),
        "the sidecar bridge still references the model registry stub"
    );
    let api = std::fs::read_to_string(repo().join("sidecar/api.mjs")).unwrap();
    assert!(
        !api.contains("export const modelRegistryStub"),
        "api.mjs still exports the model registry stub"
    );
    // The core: the typed E5S11 error constants are gone (the seams are
    // live calls).
    let execute = std::fs::read_to_string(repo().join("src/codemode/execute.rs")).unwrap();
    assert!(
        !execute.contains("E5S11_CLASSIFY") && !execute.contains("E5S11_IMAGES"),
        "the typed E5S11 error constants still exist"
    );
}

// ---------------------------------------------------------------------------
// Acceptance 1: models.classify() — mock endpoint + upstream request shape
// ---------------------------------------------------------------------------

#[test]
fn e5s11_classify_hits_the_mock_endpoint_with_the_upstream_request_shape() {
    let tmp = tmp_dir("classify");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // The mock classifier endpoint: the System One answers shape (the bool
    // answer is the wire `noul`; the usage carries token counts).
    let mock = MockProxy::start(
        r#"{"answers":{
            "approved":{"type":"noul","noul":0.97},
            "sentiment":{"type":"choice","choice":"positive",
                "probabilities":{"positive":0.9,"negative":0.05,"neutral":0.05},
                "confidence":0.9}},
            "usage":{"input_tokens":42,"output_tokens":7}}"#,
    );
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_auth(&agent, "typesafe", "e2e-classify-key");
    // The docs example (models.md §Use classifier models): jev-latest, a
    // bool + a choice question about a feedback message.
    let code = r#"
        const jev = await models.getModelOfType("classifier", "typesafe", "jev-latest");
        const result = await models.classify(jev, {
            state: { message: "The change works, thanks." },
            questions: {
                approved: {
                    type: "bool",
                    instructions: "Does the user approve of the result?",
                    criteria: { true: "Approval", false: "No approval" },
                },
                sentiment: {
                    type: "choice",
                    instructions: "How does the user feel about the product?",
                    criteria: { positive: "Satisfied", negative: "Unhappy", neutral: "Neither" },
                },
            },
        });
        if (result.stopReason !== "stop") return "CLASSIFY-ERR: " + result.errorMessage;
        return JSON.stringify(result);
    "#;
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        code,
        &[("TYPESAFE_BASE_URL", &mock.base)],
    );
    let text = result_text(&m);
    assert!(!text.contains("CLASSIFY-ERR"), "{text}");
    // The parsed result reaches the script: the bool answer is the public
    // `bool` shape (probability), the choice answer keeps its
    // probabilities/confidence, the usage is priced (jev-latest costs 0).
    let result = result_json(&text);
    assert_eq!(result["provider"], json!("typesafe"));
    assert_eq!(result["model"], json!("jev-latest"));
    assert_eq!(
        result["answers"]["approved"],
        json!({"type": "bool", "probability": 0.97})
    );
    assert_eq!(result["answers"]["sentiment"]["type"], json!("choice"));
    assert_eq!(result["answers"]["sentiment"]["choice"], json!("positive"));
    assert_eq!(result["answers"]["sentiment"]["confidence"], json!(0.9));
    assert_eq!(result["usage"]["input"], json!(42));
    assert_eq!(result["usage"]["output"], json!(7));
    assert_eq!(result["usage"]["totalTokens"], json!(49));
    // jev-latest carries no catalog price — the usage reports tokens at no
    // cost (the script's JSON round-trip serializes 0.0 as 0).
    assert_eq!(result["usage"]["cost"]["total"].as_f64(), Some(0.0));
    // The mock endpoint saw the upstream request shape: POST /systemone,
    // bearer auth, `{model, state, questions}` with the bool → `noul` wire
    // mapping (the choice question is untouched).
    assert_eq!(mock.hits(), 1);
    let req = mock.first_request();
    assert!(req.line.starts_with("POST /systemone"), "{}", req.line);
    assert!(
        req.headers
            .iter()
            .any(|h| h == "authorization: bearer e2e-classify-key"),
        "{:?}",
        req.headers
    );
    assert_eq!(req.body["model"], json!("jev-latest"));
    assert_eq!(
        req.body["state"],
        json!({"message": "The change works, thanks."})
    );
    assert_eq!(req.body["questions"]["approved"]["type"], json!("noul"));
    assert_eq!(req.body["questions"]["sentiment"]["type"], json!("choice"));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A classifier wire failure settles as the error result (classify never
/// throws on provider errors) — the mock answers a 500, the script sees
/// `stopReason: "error"` with the message.
#[test]
fn e5s11_classify_provider_failure_settles_as_the_error_result() {
    let tmp = tmp_dir("classify-err");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // A 2xx body carrying an `error` field is the wire's provider failure.
    let mock = MockProxy::start(r#"{"error":"model overloaded"}"#);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_auth(&agent, "typesafe", "e2e-classify-key");
    let code = r#"
        const jev = await models.getModelOfType("classifier", "typesafe", "jev-latest");
        const result = await models.classify(jev, {
            state: { message: "hi" },
            questions: { ok: { type: "bool", instructions: "Ok?", criteria: { true: "yes", false: "no" } } },
        });
        return result.stopReason + ": " + (result.errorMessage ?? "");
    "#;
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        code,
        &[("TYPESAFE_BASE_URL", &mock.base)],
    );
    let text = result_text(&m);
    assert!(text.contains("error:"), "{text}");
    assert!(text.contains("model overloaded"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 2: models.generateImages() — the fixture image reaches the script
// ---------------------------------------------------------------------------

#[test]
fn e5s11_generate_images_returns_the_fixture_image_to_the_script() {
    let tmp = tmp_dir("images");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // The mock image endpoint: the OpenRouter chat-completions response —
    // text content + the generated image as a `data:` URL + usage.
    let mock = MockProxy::start(&format!(
        r#"{{"id":"gen-1","choices":[{{"message":{{"role":"assistant","content":"Here is the fox.","images":[{{"image_url":"data:image/png;base64,{PNG_1X1}"}}]}}}}],
        "usage":{{"prompt_tokens":10,"completion_tokens":4}}}}"#
    ));
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_auth(&agent, "openrouter", "e2e-image-key");
    // The docs example (models.md §Use image models): the painter model, a
    // text prompt; the generated image block is shown with `image()` (the
    // prelude attaches it to the result — the full upstream path).
    let code = r#"
        const painter = await models.getModelOfType("image", "openrouter", "google/gemini-2.5-flash-image");
        const result = await models.generateImages(painter, {
            input: [{ type: "text", text: "A red fox in the snow, watercolor" }],
        });
        if (result.stopReason !== "stop") return "IMAGES-ERR: " + result.errorMessage;
        for (const block of result.output) if (block.type === "image") image(block);
        return JSON.stringify({
            stopReason: result.stopReason,
            types: result.output.map((b) => b.type),
            text: result.output.find((b) => b.type === "text")?.text,
            image: (() => { const b = result.output.find((b) => b.type === "image"); return b ? { mimeType: b.mimeType, data: b.data } : null; })(),
            usage: result.usage,
        });
    "#;
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        code,
        &[("OPENROUTER_BASE_URL", &mock.base)],
    );
    let text = result_text(&m);
    assert!(!text.contains("IMAGES-ERR"), "{text}");
    let result = result_json(&text);
    assert_eq!(result["stopReason"], json!("stop"));
    assert_eq!(result["types"], json!(["text", "image"]));
    assert_eq!(result["text"], json!("Here is the fox."));
    // The fixture image reaches the script in the upstream shape: the base64
    // data + the mimeType.
    assert_eq!(result["image"]["mimeType"], json!("image/png"));
    assert_eq!(result["image"]["data"], json!(PNG_1X1));
    assert_eq!(result["usage"]["input"], json!(10));
    assert_eq!(result["usage"]["output"], json!(4));
    // The `image()` call attached the generated block to the tool result.
    let has_image = m
        .get("content")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        })
        .unwrap_or(false);
    assert!(
        has_image,
        "the image() block is missing from the result: {m}"
    );
    // The mock endpoint saw the upstream request shape: POST
    // /chat/completions, bearer auth, `stream: false` + the modalities from
    // the catalog entry's output, the user message content.
    assert_eq!(mock.hits(), 1);
    let req = mock.first_request();
    assert!(
        req.line.starts_with("POST /chat/completions"),
        "{}",
        req.line
    );
    assert!(
        req.headers
            .iter()
            .any(|h| h == "authorization: bearer e2e-image-key"),
        "{:?}",
        req.headers
    );
    assert_eq!(req.body["model"], json!("google/gemini-2.5-flash-image"));
    assert_eq!(req.body["stream"], json!(false));
    assert_eq!(req.body["modalities"], json!(["image", "text"]));
    assert_eq!(
        req.body["messages"][0],
        json!({"role": "user", "content": [{"type": "text", "text": "A red fox in the snow, watercolor"}]})
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 3: the registry resolves the classifier/image roles from the
// frozen catalog (the snapshot counts; the in-crate registry tests pin the
// same counts against catalog/data)
// ---------------------------------------------------------------------------

#[test]
fn e5s11_registry_lists_the_frozen_catalog_classifier_and_image_roles() {
    let tmp = tmp_dir("catalog");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // No mock endpoint, no credentials: the catalog methods list the frozen
    // catalog — the 73 classifier / 72 image entries the registry exposes of
    // the 2026-11-16 snapshot (the audit's frozen-catalog row; the per-
    // `provider/id` dedupe shadows the gpt-6-luna classifier entry with its
    // chat twin — registry.rs pins the same counts), resolved by role.
    let code = r#"
        const classifiers = await models.getAvailableOfType("classifier");
        const images = await models.getAvailableOfType("image");
        const jev = await models.getModelOfType("classifier", "typesafe", "jev-latest");
        const painter = await models.getModelOfType("image", "openrouter", "google/gemini-2.5-flash-image");
        const chat = await models.getModelOfType("classifier", "typesafe", "not-a-classifier");
        return JSON.stringify({
            classifiers: classifiers.length,
            images: images.length,
            jevApi: jev.api,
            painterApi: painter.api,
            wrongRole: chat === undefined,
            allClassifiers: classifiers.every((m) => m.type === "classifier"),
            allImages: images.every((m) => m.type === "image"),
        });
    "#;
    let m = run_codemode(&tmp, &core_ext, &fake_node, code, &[]);
    let text = result_text(&m);
    let result = result_json(&text);
    assert_eq!(result["classifiers"], json!(73), "{text}");
    assert_eq!(result["images"], json!(72), "{text}");
    assert_eq!(result["jevApi"], json!("typesafe-system-one"));
    assert_eq!(result["painterApi"], json!("openrouter-images"));
    assert_eq!(result["wrongRole"], json!(true));
    assert_eq!(result["allClassifiers"], json!(true));
    assert_eq!(result["allImages"], json!(true));
    let _ = std::fs::remove_dir_all(&tmp);
}
