//! No-API PTY acceptance for exact historical shapes, widths and both REPLs.
//! Live tool selection and durable delivery are covered by `pty_agent_directory`.
mod common;

use common::TestEnv;
use runtime::{ContentBlock, ConversationMessage, Session};
use serde_json::{json, Value};

fn add(session: &mut Session, id: &str, name: &str, input: &Value, output: &Value, error: bool) {
    session
        .push_user_text("Review the mailbox result.")
        .unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![
            ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input: input.to_string(),
                thought_signature: None,
            },
        ]))
        .unwrap();
    session
        .push_message(ConversationMessage::tool_result(
            id,
            name,
            output
                .as_str()
                .map_or_else(|| output.to_string(), str::to_string),
            error,
        ))
        .unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: format!("Recorded {id}."),
        }]))
        .unwrap();
}

fn replay(env: &TestEnv, source: &Session, marker: &str, widths: &[u16], check: impl Fn(&str)) {
    // Historical JSON is still supported. The real delivery journey also
    // exercises the current append log, so both restoration formats are covered.
    let path = env.workspace_root().join("a2a-history.json");
    std::fs::write(&path, source.to_json().unwrap().render()).unwrap();
    let original = Session::load_from_path(&path).unwrap().messages().to_vec();
    for mode in ["off", "queue"] {
        for &width in widths {
            let mut cli = env.spawn_with_env(
                &[
                    "--resume",
                    path.to_str().unwrap(),
                    "--permission-mode",
                    "read-only",
                ],
                &[("SUDOCODE_INTERRUPT_QUEUE_MODE", mode)],
            );
            cli.resize(180, width).unwrap();
            let screen = common::expect_screen_settled(
                &cli,
                |screen| screen.contains(marker),
                env.timeout(),
                "replayed A2A cards",
            );
            // Rejoin the common left-frame's wrapped rows when checking exact addresses.
            let copy = screen
                .lines()
                .map(|line| line.trim().strip_prefix("│ ").unwrap_or(line.trim()))
                .collect::<Vec<_>>()
                .join("");
            check(&copy);
            assert!(!screen.contains('�'), "UTF-8 was damaged: {screen}");
            assert!(
                !screen.contains("\"routing\""),
                "raw routing JSON leaked: {screen}"
            );
            common::expect_input_line_cleared(&cli, env.timeout(), "replay ready");
            cli.send("/exit").unwrap();
            common::expect_input_line(&cli, "/exit", env.timeout(), "exit typed");
            cli.send("\r").unwrap();
            assert_eq!(cli.expect_eof().unwrap(), 0);
            let restored = Session::load_from_path(&path).unwrap();
            assert_eq!(
                restored.messages(),
                original,
                "display must preserve full source blocks"
            );
            assert_eq!(
                env.captured_message_count(),
                0,
                "replay never calls the model"
            );
        }
    }
}

#[test]
fn narrow_peer_headers_keep_sender_verification_and_directory_counts() {
    let env = TestEnv::new_mock("peer-header-wrap");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    add(
        &mut source,
        "directory",
        "agent_list",
        &json!({"active_only": true}),
        &json!({"agents":[]}),
        false,
    );
    source
        .push_user_text(concat!(
            "<mailbox-message from=\"reviewer-验证-0123456789\" verified=\"true\" summary=\"Ready\">\n",
            "Peer body\n</mailbox-message>"
        ))
        .unwrap();
    source
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "Replay complete.".into(),
        }]))
        .unwrap();
    replay(&env, &source, "Replay complete.", &[32, 100], |screen| {
        for expected in [
            "AgentList · active only · 0 agents",
            "Message from reviewer-验证-0123456789 · verified",
            "Summary: Ready",
            "Peer body",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "missing {expected}: {screen}"
            );
        }
    });
}

#[test]
fn send_replay_keeps_receipts_addresses_errors_and_bounded_previews() {
    let env = TestEnv::new_mock("send-card-history");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    let address = "reviewer-具体地址-1234567890123456789012345678901234567890";
    let message = "验证完成，保留完整原文。\nSecond preview line.\nThird preview line.\nFourth preview line.\nFifth preview line.\nSixth preview line.\nHIDDEN-TAIL-ONLY-IN-SESSION";
    add(
        &mut source,
        "plain",
        "send",
        &json!({"to":address,"summary":"验证结果摘要","message":message}),
        &json!({"success":true,"message":"Message sent to the inbox", "routing":{
            "target":format!("@{address}"),"summary":"验证结果摘要","content":message,
            "mailbox_path":"HIDDEN-MAILBOX-PATH",
        }}),
        false,
    );
    add(
        &mut source,
        "empty-broadcast",
        "send",
        &json!({"to":"*","summary":"Empty team","message":"Nobody is registered"}),
        &json!({"success":true,"message":"No teammates to broadcast to","recipients":[]}),
        false,
    );
    add(
        &mut source,
        "broadcast",
        "send",
        &json!({"to":"*","summary":"Team note","message":"Review complete"}),
        &json!({"success":true,"recipients":["peer-one","peer-two"]}),
        false,
    );
    add(
        &mut source,
        "structured",
        "Send",
        &json!({"to":"worker-42","message":{"type":"plan_approval_response","approve":false,
            "feedback":"Please include the missing validation.","request_id":"plan-42"}}),
        &json!({"success":true,"request_id":"plan-42"}),
        false,
    );
    add(
        &mut source,
        "failed",
        "send",
        &json!({"to":address,"summary":"Failure","message":"retry"}),
        &json!("Mailbox enumeration failed: permission denied"),
        true,
    );
    add(
        &mut source,
        "unfamiliar",
        "send",
        &json!({"to":"future-peer","message":"future"}),
        &json!({"future_receipt":"UNFAMILIAR-RESULT-RETAINED"}),
        false,
    );
    let widths = &[32, 52, 120];
    replay(&env, &source, "Recorded unfamiliar.", widths, |screen| {
        for expected in [
            "Send →",
            address,
            "Summary: 验证结果摘要",
            "Sent to inbox",
            "Third preview line.",
            "Fourth preview line.",
            "Fifth preview line.",
            "Sixth preview line.",
            "+1 more line",
            "full output preserved in session",
            "No recipients · no inboxes written",
            "Written to 2 inboxes: peer-one, peer-two",
            "plan_approval_response · rejected",
            "Request: plan-42",
            "permission denied",
            "UNFAMILIAR-RESULT-RETAINED",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "missing {expected}: {screen}"
            );
        }
        assert!(!screen.contains("HIDDEN-TAIL-ONLY-IN-SESSION"));
        assert!(!screen.contains("HIDDEN-MAILBOX-PATH"));
        assert!(
            !screen.contains("To: "),
            "recipient is already in the title"
        );
        assert_eq!(
            screen.matches(address).count(),
            2,
            "success and error each show the complete address once: {screen}"
        );
        assert!(
            screen.contains(&format!(
                "Send → {address} · Sent to inboxSummary: 验证结果摘要"
            )),
            "the receipt belongs to the title, before the labeled summary: {screen}"
        );
    });
}

#[test]
fn send_replay_separates_current_and_earlier_outcomes_within_the_display_budget() {
    let env = TestEnv::new_mock("send-card-outcomes");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    let input = json!({"to":"*", "message":"team update", "summary":"review"});
    let mut earlier = vec![format!(
        "Earlier queued send {} to {}: delivery unknown after 2 attempts",
        "a".repeat(128),
        "b".repeat(64)
    )];
    for index in 1..17 {
        earlier.push(format!("Earlier queued send prior-{index:02}: delivered"));
    }
    add(
        &mut source,
        "many",
        "send",
        &input,
        &json!({"success":true,"recipients":["now","also"],"earlier_queued_sends":earlier}),
        false,
    );
    let failure = format!(
        "Broadcast stopped at peer. Do not repeat the broadcast.\n{}\n\
         Confirmed appends = [a]\nNot attempted = [c]\n\
         Earlier queued send old to bob: delivered after retry",
        "x".repeat(230)
    );
    add(
        &mut source,
        "partial",
        "send",
        &input,
        &json!(failure),
        true,
    );
    replay(&env, &source, "Recorded partial.", &[52, 120], |screen| {
        for expected in [
            "Written to 2 inboxes: now, also",
            "delivery unknown after 2 attempts",
            "prior-14",
            "+2 more lines",
            "full output preserved in session",
            "Do not repeat the broadcast.",
            "Confirmed appends = [a]",
            "Not attempted = [c]",
            "Earlier queued send old to bob: delivered after retry",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "{expected}: {screen}"
            );
        }
        assert!(!screen.contains("prior-15"));
        assert!(!screen.contains("prior-16"));
    });
}

#[test]
fn send_summary_and_body_keep_independent_preview_limits() {
    let env = TestEnv::new_mock("send-preview-limits");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    let summary = format!("summary-start {} SUMMARY-HIDDEN", "界".repeat(400));
    let body = "BODY-ONE\nBODY-TWO\nBODY-THREE\nBODY-FOUR\nBODY-FIVE\nBODY-SIX\nBODY-HIDDEN";
    add(
        &mut source,
        "summary-limit",
        "send",
        &json!({"to":"peer","summary":summary,"message":body}),
        &json!({"success":true}),
        false,
    );
    let long_body = format!("CHAR-CAP-START {} CHAR-CAP-END", "界".repeat(1200));
    add(
        &mut source,
        "body-limit",
        "send",
        &json!({"to":"peer","message":long_body}),
        &json!({"success":true}),
        false,
    );
    replay(
        &env,
        &source,
        "Recorded body-limit.",
        &[52, 120],
        |screen| {
            for marker in [
                "Summary: summary-start",
                "BODY-ONE",
                "BODY-SIX",
                "CHAR-CAP-START",
                "full output preserved in session",
            ] {
                assert!(screen.contains(marker), "missing {marker}: {screen}");
            }
            for hidden in ["SUMMARY-HIDDEN", "BODY-HIDDEN", "CHAR-CAP-END"] {
                assert!(
                    !screen.contains(hidden),
                    "preview leaked {hidden}: {screen}"
                );
            }
        },
    );
}

#[test]
fn agent_list_replay_distinguishes_unknown_liveness_descriptions_empty_and_truncated_lists() {
    let env = TestEnv::new_mock("agent-list-card-history");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    add(
        &mut source,
        "directory",
        "agent_list",
        &json!({}),
        &json!({"count":4,"agents":[
            {"kind":"peer","name":"peer-未知状态","send_to":"peer-未知状态"},
            {"kind":"peer","name":"described-peer","send_to":"described-peer",
                "description":"Coordinating Mac fixtures","description_updated_at":"2026-01-02T03:04:05Z"},
            {"kind":"subagent","name":"reviewer","send_to":"worker-exact-address-42",
                "active":true,"role":"review","task_id":"task-42"},
            {"kind":"subagent","name":"writer","send_to":"worker-43","active":false},
        ]}),
        false,
    );
    add(
        &mut source,
        "empty",
        "agent_list",
        &json!({"active_only":true}),
        &json!({"count":0,"agents":[]}),
        false,
    );
    let agents: Vec<_> = (0..18)
        .map(|n| {
            json!({"kind":"peer","name":format!("listed-{n:02}"),
        "send_to":format!("listed-{n:02}")})
        })
        .collect();
    add(
        &mut source,
        "many",
        "agent_list",
        &json!({}),
        &json!({"count":18,"agents":agents}),
        false,
    );
    add(
        &mut source,
        "list-error",
        "agent_list",
        &json!({}),
        &json!("Agent enumeration unavailable"),
        true,
    );
    let widths = &[52, 120];
    replay(&env, &source, "Recorded list-error.", widths, |screen| {
        for expected in [
            "AgentList · 4 agents",
            "peer  peer-未知状态",
            "peer  described-peer · Coordinating Mac fixtures · updated",
            "subagent  reviewer",
            "send_to=worker-exact-address-42 · active",
            "role=review · task_id=task-42",
            "send_to=worker-43 · inactive",
            "active only · 0 agents",
            "No agents found",
            "18 agents",
            "listed-17",
            "Agent enumeration unavailable",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "missing {expected}: {screen}"
            );
        }
        assert!(
            common::screen_contains(screen, "d ago"),
            "description age is visible: {screen}"
        );
        assert!(
            !screen.contains("full list preserved in session"),
            "a directory that fits is listed whole: {screen}"
        );
        assert!(!screen.contains("peer-未知状态 · active"));
        assert!(!screen.contains("peer-未知状态 · inactive"));
        assert!(!screen.contains("online"));
    });
}

#[test]
fn a_large_agent_list_shows_the_active_agents_and_counts_the_rest() {
    let env = TestEnv::new_mock("agent-list-large-card-history");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    let directory = |id: &str, active: usize, total: usize| {
        let agents: Vec<_> = (0..total)
            .map(|n| {
                let state = if n < active { "here" } else { "gone" };
                let name = format!("{id}-{state}-{n:03}");
                json!({"kind":"peer","name":name,"send_to":name,"active":n < active})
            })
            .collect();
        json!({"count":total,"agents":agents})
    };
    // Mostly gone, more here than fit, and nobody seen at all.
    for (id, active, total) in [("few", 3, 60), ("crowd", 55, 70), ("dark", 0, 53)] {
        add(
            &mut source,
            id,
            "agent_list",
            &json!({}),
            &directory(id, active, total),
            false,
        );
    }
    replay(&env, &source, "Recorded dark.", &[120], |screen| {
        for expected in [
            "AgentList · 60 agents",
            "peer  few-here-002 · online",
            "+57 inactive agents · full list preserved in session",
            "AgentList · 70 agents",
            "peer  crowd-here-049 · online",
            "+20 agents (5 active) · full list preserved in session",
            "AgentList · 53 agents",
            "peer  dark-gone-049",
            "+3 agents · full list preserved in session",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "missing {expected}: {screen}"
            );
        }
        for hidden in [
            "few-gone-003",
            "crowd-here-050",
            "crowd-gone-055",
            "dark-gone-050",
        ] {
            assert!(!screen.contains(hidden), "{hidden} is counted, not listed");
        }
    });
}

#[test]
fn agent_list_cards_mark_online_peers() {
    let env = TestEnv::new_mock("agent-list-online-card-history");
    let mut source = Session::new().with_workspace_root(env.workspace_root());
    add(
        &mut source,
        "presence",
        "agent_list",
        &json!({}),
        &json!({"count":3,"agents":[
            {"kind":"peer","name":"online-peer","send_to":"online-peer","active":true},
            {"kind":"peer","name":"quiet-peer","send_to":"quiet-peer","active":false},
            {"kind":"subagent","name":"helper","send_to":"task-7","active":false,"task_id":"task-7"},
        ]}),
        false,
    );
    replay(&env, &source, "Recorded presence.", &[52, 120], |screen| {
        for expected in [
            "AgentList · 3 agents",
            "peer  online-peer · online",
            "subagent  helper · send_to=task-7 · inactive",
        ] {
            assert!(
                common::screen_contains(screen, expected),
                "missing {expected}: {screen}"
            );
        }
        assert!(!screen.contains("quiet-peer · "));
    });
}
