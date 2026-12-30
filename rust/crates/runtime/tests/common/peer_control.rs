//! A real peer receiver must wait for peer mail, not ACP frames in the same log.
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use a2a::session::{SessionCodec, SessionEndpoint, SessionPayload, SessionSide};
use runtime::mailbox::Mailbox;
use runtime::nexus_mailbox::{AgentCredential, Config};
use serde_json::json;

#[test]
#[ignore = "requires the two minted identities from run-managed-subprocess.sh"]
fn live_peer_poll_waits_past_control_frames_and_preserves_acknowledgement() {
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap();
    let native =
        AgentCredential::load(&std::env::var("NEXUS_A2A_NATIVE_CERT_DIR").unwrap()).unwrap();
    let controller =
        AgentCredential::load(&std::env::var("NEXUS_A2A_TEST_CERT_DIR").unwrap()).unwrap();
    assert_ne!(native.agent, controller.agent);
    let receiver_client = Config {
        endpoint: endpoint.clone(),
        agent: native.agent.clone(),
        tls: native.tls,
    }
    .connect()
    .unwrap();
    let sender = super::dial(&endpoint);
    let receiver = Arc::new(Mailbox::over_nexus_mtls(
        receiver_client,
        &native.agent,
        "",
        "root",
    ));
    receiver.ensure_conversation(&controller.agent).unwrap();
    let channel = SessionEndpoint::new(
        native.agent.clone(),
        controller.agent.clone(),
        format!("peer-control-{}", super::fresh()),
    );
    let mut codec = SessionCodec::new(channel.clone(), SessionSide::Controller).unwrap();
    let control = codec
        .encode(SessionPayload::Rpc {
            message: json!({"jsonrpc":"2.0","method":"session/list","id":"control-only","params":{}}),
        })
        .unwrap();
    let start = sender
        .stream_write(&channel.transcript, control, "")
        .unwrap();
    let (result, receive) = mpsc::sync_channel(1);
    let reader = Arc::clone(&receiver);
    let peer = controller.agent.clone();
    let worker = thread::spawn(move || {
        let _ = result.send(reader.poll_conversation(&peer, start, 5_000));
    });
    let early = receive.recv_timeout(Duration::from_secs(1));
    // Always complete and join the real reader, including on the old behavior.
    let body = format!("PEER_AFTER_CONTROL_{}", super::fresh());
    super::send_to(&sender, &controller.agent, &native.agent, &body, "").unwrap();
    let result = match early {
        Err(mpsc::RecvTimeoutError::Timeout) => receive.recv_timeout(Duration::from_secs(5)),
        outcome => outcome,
    };
    worker.join().unwrap();
    let (messages, next) = result.unwrap().unwrap();
    assert_eq!(
        messages.len(),
        1,
        "control-only traffic ended the peer wait"
    );
    assert_eq!(messages[0].body, body);
    assert!(next > start);
    assert_eq!(receiver.read_position(&controller.agent).unwrap(), None);
    let unread = receiver.read_unread(&controller.agent).unwrap().unwrap();
    assert_eq!(unread.messages().len(), 1);
    assert_eq!(unread.messages()[0].body, body);
    unread.acknowledge().unwrap();
    assert_eq!(
        receiver.read_position(&controller.agent).unwrap(),
        Some(next)
    );
    let resumed = receiver.read_unread(&controller.agent).unwrap().unwrap();
    assert_eq!(resumed.messages().len(), 0);
}
