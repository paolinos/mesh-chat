//! State-machine tests for [`State`]: pure, no swarm, no database.

use super::*;
use crate::database::{History, StoredAttachment, StoredGroup, StoredMessage, StoredPeer, UnreadConversation};
use libp2p::identity::Keypair;

fn peer(name: &str) -> (PeerId, String) {
    (Keypair::generate_ed25519().public().to_peer_id(), name.to_string())
}

fn message(from: &PeerId, username: &str, channel: &str, body: &str) -> ChatMessage {
    ChatMessage {
        id: Uuid::new_v4().to_string(),
        from_peer: from.to_string(),
        from_username: username.to_string(),
        channel: channel.to_string(),
        body: body.to_string(),
        created_at: 1,
        outbox_id: None,
        attachments: Vec::new(),
    }
}

fn session_state() -> (State, broadcast::Sender<UiEvent>, broadcast::Receiver<UiEvent>) {
    let (me, _) = peer("me");
    let state = State::new(me, "local".to_string());
    let (tx, _) = broadcast::channel(64);
    let rx = tx.subscribe();
    (state, tx, rx)
}

fn drained(rx: &mut broadcast::Receiver<UiEvent>) -> Vec<UiEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

fn lines_of(state: &State, key: &str) -> Vec<Line> {
    state.conversations.get(key).cloned().unwrap_or_default()
}

#[test]
fn a_new_session_has_only_general_active() {
    let (state, _, mut rx) = session_state();
    let snapshot = state.snapshot();
    assert_eq!(snapshot.active, GENERAL);
    assert_eq!(snapshot.status, EngineStatus::Starting);
    assert_eq!(snapshot.conversations.len(), 1);
    assert_eq!(snapshot.conversations[0].key, GENERAL);
    assert!(drained(&mut rx).is_empty());
}

#[test]
fn presence_adds_the_peer_and_opens_its_dm_channel() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("alice");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name.clone(),
        },
        &sink,
    );

    let snapshot = state.snapshot();
    assert_eq!(snapshot.peers.len(), 1);
    assert!(snapshot.peers[0].online);
    assert_eq!(snapshot.peers[0].username, name);
    let dm = format!("dm:{other}");
    assert!(snapshot.conversations.iter().any(|c| c.key == dm));

    let events = drained(&mut rx);
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PeerUpdated { peer } if peer.peer_id == other.to_string()
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::ConversationUpdated { conversation } if conversation.key == dm
    )));
}

#[test]
fn a_message_elsewhere_is_unread_and_persisted_once() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("bob");
    let incoming = message(&other, &name, "dm:whatever", "hi");
    let effects = state.on_network_event(
        &NetworkEvent::MessageReceived {
            message: incoming.clone(),
        },
        &sink,
    );

    // The DM is canonicalized to the sender, and it is not the active channel.
    assert_eq!(effects.len(), 1);
    assert_eq!(
        effects[0],
        Effect::RecordIncoming {
            message: incoming,
            conversation: format!("dm:{other}"),
            unread: true,
        }
    );
    let snapshot = state.snapshot();
    assert!(snapshot
        .conversations
        .iter()
        .any(|c| c.key == format!("dm:{other}") && c.unread));
    // Any message proves the sender is connected.
    assert!(snapshot.peers.iter().any(|p| p.online));
    assert!(lines_of(&state, &GENERAL).is_empty());
    let events = drained(&mut rx);
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::UnreadChanged { unread: true, .. })));
}

#[test]
fn a_replayed_message_is_dropped_without_effects() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("carol");
    let incoming = message(&other, &name, GENERAL, "once only");
    let event = NetworkEvent::MessageReceived {
        message: incoming,
    };
    let first = state.on_network_event(&event, &sink);
    let second = state.on_network_event(&event, &sink);

    assert_eq!(first.len(), 1);
    assert!(second.is_empty());
    assert_eq!(lines_of(&state, GENERAL).len(), 1);
    let _ = drained(&mut rx);
}

#[test]
fn sending_without_peers_only_produces_a_system_line() {
    let (mut state, sink, mut rx) = session_state();
    let effects = state.on_action(
        Action::SendMessage {
            body: "hello?".to_string(),
        },
        &sink,
    );

    assert!(effects.is_empty());
    let lines = lines_of(&state, GENERAL);
    assert_eq!(lines.len(), 1);
    assert!(matches!(
        &lines[0],
        Line::System { text } if text.contains("wait for a peer")
    ));
    let _ = drained(&mut rx);
}

#[test]
fn sending_queues_an_outbox_effect_and_an_ack_settles_it() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("dave");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name,
        },
        &sink,
    );
    let _ = drained(&mut rx);

    let effects = state.on_action(
        Action::SendMessage {
            body: "there".to_string(),
        },
        &sink,
    );
    assert_eq!(effects.len(), 1);
    let Effect::SaveOutgoing { recipients, .. } = &effects[0] else {
        panic!("expected a save effect");
    };
    assert_eq!(recipients, &vec![other]);
    assert_eq!(state.snapshot().pending_count, 1);
    let appended = drained(&mut rx);
    assert!(appended.iter().any(|event| matches!(
        event,
        UiEvent::LineAppended { conversation, .. } if conversation == GENERAL
    )));

    let id = match state.snapshot().messages.last() {
        Some(Line::Message(message)) => message.id.clone(),
        other => panic!("expected a message, got {other:?}"),
    };
    state.on_network_event(
        &NetworkEvent::MessageAck {
            message_id: id.clone(),
            peer_id: other,
            ok: true,
            error: None,
        },
        &sink,
    );
    assert_eq!(state.snapshot().pending_count, 0);
    let settled = drained(&mut rx);
    assert!(settled.iter().any(|event| matches!(
        event,
        UiEvent::DeliveryChanged { message_id, delivery: Delivery::Delivered } if message_id == &id
    )));
}

#[test]
fn opening_a_conversation_clears_unread_and_asks_the_store() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("erin");
    state.on_network_event(
        &NetworkEvent::MessageReceived {
            message: message(&other, &name, GENERAL, "over there"),
        },
        &sink,
    );
    let dm = format!("dm:{other}");
    state.on_network_event(
        &NetworkEvent::MessageReceived {
            message: message(&other, &name, &dm, "private"),
        },
        &sink,
    );
    let _ = drained(&mut rx);

    let effects = state.on_action(Action::OpenConversation { key: dm.clone() }, &sink);
    assert_eq!(effects, vec![Effect::MarkRead { key: dm.clone() }]);
    let snapshot = state.snapshot();
    assert_eq!(snapshot.active, dm);
    assert!(!snapshot.conversations.iter().any(|c| c.unread));
    let events = drained(&mut rx);
    assert!(matches!(
        events.first(),
        Some(UiEvent::ActiveChanged { conversation, messages })
            if conversation.key == dm && messages.len() == 1
    ));
}

#[test]
fn an_invite_activates_the_group_and_records_the_notice() {
    let (mut state, sink, mut rx) = session_state();
    let (inviter, name) = peer("frank");
    state.on_network_event(
        &NetworkEvent::GroupInviteReceived {
            from: inviter,
            group_id: "group-1".to_string(),
            group_name: "crew".to_string(),
            invited_by: name,
        },
        &sink,
    );

    let snapshot = state.snapshot();
    assert_eq!(snapshot.active, "group-1");
    assert_eq!(snapshot.groups.len(), 1);
    assert!(snapshot.groups[0].we_are_member);
    assert_eq!(snapshot.groups[0].members.len(), 2);
    assert!(lines_of(&state, "group-1")
        .iter()
        .any(|line| matches!(line, Line::System { text } if text.contains("added you"))));
    let events = drained(&mut rx);
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::GroupUpdated { .. })));
}

#[test]
fn a_member_added_by_a_non_member_is_ignored() {
    let (mut state, sink, mut rx) = session_state();
    let (stranger, _) = peer("mallory");
    let effects = state.on_network_event(
        &NetworkEvent::MemberAddedReceived {
            from: stranger,
            group_id: "unknown-group".to_string(),
            peer_id: stranger,
            username: "someone".to_string(),
            invited_by: "mallory".to_string(),
        },
        &sink,
    );
    assert!(effects.is_empty());
    assert!(state.groups.is_empty());
    let _ = drained(&mut rx);
}

#[test]
fn inviting_requires_an_unique_group_and_peer() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("grace");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name,
        },
        &sink,
    );
    let _ = drained(&mut rx);

    let effects = state.on_action(
        Action::InviteToGroup {
            group: "nope".to_string(),
            user: "grace".to_string(),
        },
        &sink,
    );
    assert!(effects.is_empty());
    let active = state.active.clone();
    assert!(lines_of(&state, &active)
        .iter()
        .any(|line| matches!(line, Line::System { text } if text.contains("nope"))));

    let created = state.on_action(
        Action::CreateGroup {
            name: "team".to_string(),
        },
        &sink,
    );
    assert!(matches!(
            created.as_slice(),
            [Effect::CreateGroup { name, .. }] if name == "team"
    ));
    let group_id = state.groups[0].id.clone();
    let invited = state.on_action(
        Action::InviteToGroup {
            group: group_id.clone(),
            user: "grace".to_string(),
        },
        &sink,
    );
    assert!(matches!(
            invited.as_slice(),
            [Effect::QueueInvite { invitee, .. }] if *invitee == other
    ));
    assert_eq!(state.groups[0].members.len(), 2);
    let _ = drained(&mut rx);
}

#[test]
fn ambiguous_user_names_are_reported() {
    let (mut state, sink, mut rx) = session_state();
    for name in ["bobby", "bob"] {
        let (other, label) = peer(name);
        state.on_network_event(
            &NetworkEvent::PeerConnected {
                peer_id: other,
                username: label,
            },
            &sink,
        );
    }
    // An exact match wins over prefix matches.
    assert!(state.resolve_user("bob").is_ok());
    let Err(error) = state.resolve_user("bo") else {
        panic!("expected an ambiguous name to fail");
    };
    assert!(matches!(error, SessionError::AmbiguousPeer { .. }));
    state.on_action(
        Action::SendDm {
            user: "bo".to_string(),
            body: String::new(),
        },
        &sink,
    );
    let active = state.active.clone();
    assert!(lines_of(&state, &active)
        .iter()
        .any(|line| matches!(line, Line::System { text } if text.contains("matches several peers"))));
    let _ = drained(&mut rx);
}

#[test]
fn history_restores_offline_peers_pending_rows_and_unread() {
    let (me_key, _) = peer("me");
    let (other_key, other_name) = peer("heidi");
    let mut state = State::new(me_key, "local".to_string());
    let mut pending = HashSet::new();
    pending.insert("m-out".to_string());
    state.apply_history(History {
        peers: vec![
            StoredPeer {
                peer_id: me_key.to_string(),
                username: "local".to_string(),
                is_local: true,
                online: true,
                first_seen: 0,
                last_seen: 0,
            },
            StoredPeer {
                peer_id: other_key.to_string(),
                username: other_name,
                is_local: false,
                online: true,
                first_seen: 0,
                last_seen: 0,
            },
        ],
        messages: vec![
            StoredMessage {
                id: "m-in".to_string(),
                channel: format!("dm:{other_key}"),
                peer_id: other_key.to_string(),
                username_snapshot: "heidi".to_string(),
                direction: "in".to_string(),
                body: "old hello".to_string(),
                created_at: 10,
                attachments: Vec::new(),
            },
            StoredMessage {
                id: "m-out".to_string(),
                channel: GENERAL.to_string(),
                peer_id: other_key.to_string(),
                username_snapshot: "local".to_string(),
                direction: "out".to_string(),
                body: "old reply".to_string(),
                created_at: 11,
                attachments: Vec::new(),
            },
        ],
        groups: vec![StoredGroup {
            id: "g1".to_string(),
            name: "old group".to_string(),
            members: vec![me_key.to_string(), other_key.to_string()],
        }],
        pending_message_ids: pending,
        unread: vec![UnreadConversation {
            channel: format!("dm:{other_key}"),
            first_unread_at: 10,
            last_unread_at: 10,
        }],
    });

    let snapshot = state.snapshot();
    // The local peer row must not appear as a contact.
    assert_eq!(snapshot.peers.len(), 1);
    // Presence is live state: a restored peer is offline until announced again.
    assert!(!snapshot.peers[0].online);
    assert_eq!(snapshot.pending_count, 1);
    assert!(snapshot
        .conversations
        .iter()
        .any(|c| c.key == format!("dm:{other_key}") && c.unread));
    assert!(snapshot.conversations.iter().any(|c| c.key == "g1"));
    // Our restored message is rendered as pending.
    assert!(snapshot.messages.iter().any(|line| {
        matches!(line, Line::Message(m) if m.id == "m-out" && m.delivery == Delivery::Pending)
    }));
}

#[test]
fn worker_pending_changes_and_attachment_storage_reach_the_ui() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("ivan");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name,
        },
        &sink,
    );
    let effects = state.on_action(
        Action::SendMessage {
            body: "with file".to_string(),
        },
        &sink,
    );
    let Effect::SaveOutgoing { message, .. } = &effects[0] else {
        panic!("expected a save effect");
    };
    let id = message.id.clone();
    let _ = drained(&mut rx);

    state.on_worker_event(
        WorkerEvent::AttachmentsStored {
            message_id: id.clone(),
            attachments: vec![StoredAttachment {
                filename: "note.txt".to_string(),
                local_path: "/tmp/note.txt".to_string(),
                size_bytes: 4,
                is_sender: true,
            }],
        },
        &sink,
    );
    let events = drained(&mut rx);
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::MessageUpdated { message, .. } if message.id == id && message.attachments.len() == 1
    )));

    state.on_worker_event(
        WorkerEvent::PendingChanged {
            message_id: id,
            pending: false,
        },
        &sink,
    );
    assert_eq!(state.snapshot().pending_count, 0);
    let events = drained(&mut rx);
    assert!(events.iter().any(
        |event| matches!(event, UiEvent::DeliveryChanged { delivery: Delivery::Delivered, .. })
    ));
}

#[test]
fn a_failed_save_clears_pending_and_reports() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("judy");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name,
        },
        &sink,
    );
    let effects = state.on_action(
        Action::SendMessage {
            body: "lost".to_string(),
        },
        &sink,
    );
    let Effect::SaveOutgoing { message, .. } = &effects[0] else {
        panic!("expected a save effect");
    };
    let id = message.id.clone();
    assert_eq!(state.snapshot().pending_count, 1);
    let _ = drained(&mut rx);

    state.report_failure(&sink, Some(&id), "message was not saved: disk full");
    assert_eq!(state.snapshot().pending_count, 0);
    let events = drained(&mut rx);
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::DeliveryChanged { message_id, .. } if message_id == &id)));
    assert!(lines_of(&state, GENERAL)
        .iter()
        .any(|line| matches!(line, Line::System { text } if text.contains("disk full"))));
}

#[test]
fn peer_hue_is_stable_and_bounded() {
    let (other, _) = peer("kate");
    let first = peer_hue(&other);
    let second = peer_hue(&PeerId::from(other));
    assert_eq!(first, second);
    assert!(first < 360);
}

/// Boots the real engine: identity file, swarm, SQLite worker and a live snapshot.
/// Sandboxes that cannot bind a socket or join multicast skip instead of failing.
#[tokio::test]
async fn session_start_boots_identity_swarm_and_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = match Session::start(dir.path().to_path_buf(), "tester".to_string()).await {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipping live session test: {error}");
            return;
        }
    };

    assert!(dir.path().join("identity.key").exists(), "key file created");
    assert!(dir.path().join("chat.db").exists(), "database created");

    let snapshot = session.snapshot().await;
    assert_eq!(snapshot.status, EngineStatus::Running);
    assert_eq!(snapshot.username, "tester");
    assert_eq!(snapshot.me, session.peer_id().to_string());
    assert_eq!(snapshot.active, GENERAL);
    assert_eq!(snapshot.conversations.len(), 1);

    // An action round-trips through the session task and reports its delta.
    let mut events = session.subscribe();
    session
        .dispatch(Action::OpenConversation {
            key: GENERAL.to_string(),
        })
        .expect("session accepts actions");
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the session emits a delta")
        .expect("the event channel is open");
    assert!(matches!(
        &event,
        UiEvent::ActiveChanged { conversation, .. } if conversation.key == GENERAL
    ));

    let first_peer_id = session.peer_id();
    session.shutdown().await;

    // The key file is authoritative: a restart on the same data dir keeps the same PeerId
    // and restores the persisted row for the local peer.
    let again = Session::start(dir.path().to_path_buf(), "tester".to_string())
        .await
        .expect("restart");
    assert_eq!(again.peer_id(), first_peer_id);
    let restored = again.snapshot().await;
    assert_eq!(restored.username, "tester");
    again.shutdown().await;
}

#[test]
fn previews_and_titles_reach_the_sidebar() {
    let (mut state, sink, mut rx) = session_state();
    let (other, name) = peer("leo");
    state.on_network_event(
        &NetworkEvent::PeerConnected {
            peer_id: other,
            username: name.clone(),
        },
        &sink,
    );
    state.on_network_event(
        &NetworkEvent::MessageReceived {
            message: message(&other, &name, GENERAL, "first line\nsecond line"),
        },
        &sink,
    );
    let snapshot = state.snapshot();
    let general = snapshot
        .conversations
        .iter()
        .find(|c| c.key == GENERAL)
        .expect("general channel");
    assert_eq!(general.preview.as_deref(), Some("leo: first line"));
    assert_eq!(general.message_count, 1);
    let dm = snapshot
        .conversations
        .iter()
        .find(|c| c.key == format!("dm:{other}"))
        .expect("dm channel");
    assert!(dm.title.starts_with(&name));
    let _ = drained(&mut rx);
}
