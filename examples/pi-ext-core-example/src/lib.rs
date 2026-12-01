//! Example core extension (WP-1206, ADR 0006): a cdylib the host
//! `dlopen`s and drives through the [`pi_ext::core::PiCoreApi`] vtable.
//!
//! The registered surface (each exercised by the dlopen test host in
//! `tests/host.rs`):
//! - tool `echo` — the JSON round-trip (`invoke_tool`), with a
//!   required `msg` (missing/non-string → an `isError` tool result —
//!   the reference validation the core-ext ports copy),
//! - tool `nested` — `execute_tool` into the host's own tool,
//! - command `info` — the init-time vtable report (`get_flag`,
//!   `initial_ctx`),
//! - command `ui` — `ui_request` dialogs + a fire-and-forget `notify`,
//! - command `pane` — a `ui.custom` pane: the component's first host
//!   call is `next_key` (before any `update` — the shared lazy-open
//!   must open the pane on it), then one `update`, then `done` with
//!   the key that drove it; `args: "hang"` = a hung component (the
//!   pane's capability timeout must resolve it),
//! - command `boom` — panics (the ADR 0006 fault boundary),
//! - flag `who`, shortcut `Ctrl+X`, provider `faketest` (provider
//!   streams), MCP forward `docs` (a load-time `register_mcp_server`).
//!
//! The entry is the ABI symbol `pi_ext_core_init_v1` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, ENTRY_SYMBOL, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{
    Command, Extension, ExtensionContext, Flag, FlagKind, McpServer, NotifyKind, Pane,
    PaneDescriptor, Pi, Provider, ProviderConfig, ProviderModel, Shortcut, Tool, UiDialogOptions,
};
use pi_ext::wire::{
    AgentMessage, AgentToolResult, AssistantMessage, AssistantMessageEvent, ContentBlock,
    McpServerConfig, MessageContent, PaneLine, PartialMessage, ToolCallEvent, ToolCallEventResult,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Example {
    /// The init-time vtable report (`get_flag` + `initial_ctx`), served
    /// by the `info` command.
    init_report: Arc<Mutex<Value>>,
}

impl Extension for Example {
    fn events(&self) -> Vec<&'static str> {
        vec!["tool_call"]
    }

    fn init(&mut self, pi: &mut Pi) {
        // Flag: who — registered first so the `get_flag` round-trip
        // below resolves against it (the host's CLI value wins over
        // the registered default).
        pi.register_flag(Flag::new("who", FlagKind::String).with_default(json!("world")));
        // The init-time vtable round-trips (the host records them; the
        // report is served by the `info` command).
        let who = pi.get_flag("who");
        pi.send_user_message(MessageContent::Text("example: hello".into()), None);
        pi.append_entry("example", json!({ "hello": true }));
        pi.set_session_name("example-session");
        pi.set_thinking_level("low");
        *self.init_report.lock().unwrap_or_else(|e| e.into_inner()) = json!({
            "who": who,
            "cwd": pi.ctx().cwd,
            "model": pi.ctx().model,
        });
        // Tool: echo — the JSON round-trip.
        pi.register_tool(Tool::new(
            "echo",
            "Echo the `msg` input",
            pi_ext::pi::schema::object(
                &[("msg", pi_ext::pi::schema::string(Some("What to echo")))],
                &["msg"],
            ),
            |input, _ctx| {
                Box::pin(async move {
                    // A required field is validated, never defaulted
                    // (the WP-1209 review: the ports copy this shape).
                    let msg = input
                        .get("msg")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "echo: missing or non-string 'msg'".to_string())?;
                    Ok(AgentToolResult::text(msg))
                })
            },
        ));
        // Tool: nested — `ctx.executeTool` into the host's own tool
        // (the `execute_tool` vtable call).
        pi.register_tool(Tool::new(
            "nested",
            "Run the host tool and report its result",
            pi_ext::pi::schema::object(&[], &[]),
            |_input, ctx| {
                Box::pin(async move {
                    match ctx
                        .execute_tool("hosttool", json!({ "from": "extension" }))
                        .await
                    {
                        Ok(r) => Ok(AgentToolResult::text(serde_json::to_string(&r).unwrap())),
                        Err(e) => Ok(AgentToolResult::error(e)),
                    }
                })
            },
        ));
        // Command: info — the init-time report.
        let report = Arc::clone(&self.init_report);
        pi.register_command(
            Command::new(
                "info",
                move |_args: String, _ctx: &ExtensionContext, _pi: &Pi| {
                    let report = Arc::clone(&report);
                    Box::pin(async move {
                        Some(report.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    })
                },
            )
            .with_description("The init-time vtable report"),
        );
        // Command: ui — the `ui_request` round-trips (the host answers
        // the dialogs; the fire-and-forget `notify` is dropped).
        pi.register_command(Command::new(
            "ui",
            |_args: String, ctx: &ExtensionContext, _pi: &Pi| {
                Box::pin(async move {
                    let select = ctx
                        .ui
                        .select(
                            "Pick one",
                            &["a".to_string(), "b".to_string()],
                            &UiDialogOptions::default(),
                        )
                        .await;
                    let confirm = ctx
                        .ui
                        .confirm("Ok?", "sure", &UiDialogOptions::default())
                        .await;
                    ctx.ui
                        .notify("example: hello from the extension", Some(NotifyKind::Info));
                    Some(json!({ "select": select, "confirm": confirm }))
                })
            },
        ));
        // Command: pane — the `ui.custom` custom pane (v6). The
        // component's first host call is `next_key` (before any
        // `update`): the shared lazy-open (the same `dispatch::PaneState`
        // the stdio target uses) must open the pane on it. `args: "hang"`
        // = a hung component (never done — the pane's capability
        // timeout resolves it; the seed's `paneTimeoutMs` keeps the
        // dlopen test fast).
        pi.register_command(
            Command::new(
                "pane",
                move |args: String, ctx: &ExtensionContext, _pi: &Pi| {
                    Box::pin(async move {
                        let hang = args.trim() == "hang";
                        let result = ctx
                            .ui
                            .custom(
                                Box::new(move |pane: Pane| {
                                    Box::pin(async move {
                                        if hang {
                                            // First host call is `next_key`
                                            // (the open), then nothing:
                                            // the capability timeout must
                                            // close the pane + resolve the
                                            // default.
                                            let _ = pane.next_key().await;
                                            return;
                                        }
                                        let key = pane.next_key().await;
                                        let code = key.map(|k| k.code);
                                        pane.update(&PaneDescriptor {
                                            title: Some("Example pane".into()),
                                            lines: Some(vec![PaneLine {
                                                text: format!(
                                                    "key: {}",
                                                    code.as_deref().unwrap_or_default()
                                                ),
                                            }]),
                                            ..Default::default()
                                        });
                                        pane.done(json!(code));
                                    })
                                }),
                                None,
                            )
                            .await;
                        Some(result.unwrap_or(Value::Null))
                    })
                },
            )
            .with_description("The `ui.custom` pane round-trip"),
        );
        // Command: boom — panics (the ADR 0006 fault boundary check).
        pi.register_command(Command::new(
            "boom",
            |_args: String, _ctx: &ExtensionContext, _pi: &Pi| {
                Box::pin(async move { panic!("example: intentional panic") })
            },
        ));
        // Shortcut: Ctrl+X.
        pi.register_shortcut(Shortcut::new(
            "Ctrl+X",
            |_ctx: &ExtensionContext, _pi: &Pi| Box::pin(async {}),
        ));
        // Provider: faketest — the scripted one-line echo stream
        // (provider streams cross as `provider_stream_*` calls).
        pi.register_provider(Provider::new(
            "faketest",
            ProviderConfig::new(
                vec![ProviderModel::new("echo-1").with_api("faketest-api")],
                |_model, messages, _options, emit| {
                    Box::pin(async move {
                        let echo = messages
                            .iter()
                            .rev()
                            .find_map(|m| match m {
                                AgentMessage::User(u) => match &u.content {
                                    MessageContent::Text(t) => Some(t.clone()),
                                    _ => None,
                                },
                                _ => None,
                            })
                            .unwrap_or_default();
                        let text = format!("echo: {echo}");
                        emit(AssistantMessageEvent::Start {
                            partial: PartialMessage::Sparse(
                                json!({ "role": "assistant", "content": [] }),
                            ),
                        });
                        emit(AssistantMessageEvent::TextDelta {
                            content_index: 0,
                            delta: text.clone(),
                            partial: PartialMessage::Sparse(json!({})),
                        });
                        emit(AssistantMessageEvent::Done {
                            reason: "stop".into(),
                            message: AgentMessage::Assistant(AssistantMessage {
                                content: vec![ContentBlock::Text {
                                    text,
                                    text_signature: None,
                                }],
                                stop_reason: Some("stop".into()),
                                ..Default::default()
                            }),
                        });
                    })
                },
            ),
        ));
        // MCP forward: the load-time `register_mcp_server` call.
        pi.register_mcp_server(McpServer::new(
            "docs",
            McpServerConfig {
                command: Some("docs-server".into()),
                ..Default::default()
            },
        ));
    }

    /// The `tool_call` decision: block calls flagged `dangerous`.
    fn on_tool_call(
        &self,
        _pi: &Pi,

        event: &ToolCallEvent,
        _ctx: &ExtensionContext,
    ) -> Option<ToolCallEventResult> {
        (event.input.get("dangerous") == Some(&json!(true))).then_some(ToolCallEventResult {
            block: Some(true),
            reason: Some("example: dangerous call blocked".into()),
            terminate: None,
        })
    }
}

/// The ABI entry (v1). `ENTRY_SYMBOL`/`PI_EXT_CORE_API_VERSION` are the
/// documented constants; this `#[no_mangle]` symbol is what the host
/// loads.
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for the
/// init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v1(api: *const PiCoreApi) -> i32 {
    debug_assert_eq!(PI_EXT_CORE_API_VERSION, 1);
    let _ = ENTRY_SYMBOL;
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(
        api,
        Example {
            init_report: Arc::new(Mutex::new(Value::Null)),
        },
    )
}
