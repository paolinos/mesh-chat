//! The UI contract: every frontend renders these types and nothing else.
//!
//! They are deliberately free of libp2p, rusqlite and terminal types: a `PeerId` is a
//! base-58 `String` and a timestamp is epoch milliseconds, so the same snapshot can be
//! serialized to JSON for a webview or read directly by a terminal renderer.
//!
//! A frontend pulls one [`Snapshot`] on connect, then applies the [`UiEvent`] deltas it
//! is told about. Actions go the other way as [`Action`].

use serde::{Deserialize, Serialize};

/// A peer as the UI sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerView {
    pub peer_id: String,
    pub username: String,
    /// `username · short-id`, the label used in headings and system lines.
    pub label: String,
    pub online: bool,
    /// Stable hue (0-359) derived from the peer id, identical in every frontend.
    pub hue: u32,
}

/// An attachment ready to render. `open_path` is the source path for the sender and the
/// downloaded path for the receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentView {
    pub filename: String,
    pub display_path: String,
    pub open_path: String,
}

/// Delivery state of a message we sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// At least one recipient has not acknowledged yet.
    Pending,
    /// Every recipient acknowledged (or there was nobody to acknowledge).
    Delivered,
}

impl Default for Delivery {
    fn default() -> Self {
        Delivery::Delivered
    }
}

/// One message row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageView {
    pub id: String,
    pub author: String,
    /// Author's peer id; `None` when the author is unknown.
    pub peer_id: Option<String>,
    pub body: String,
    /// Epoch milliseconds.
    pub created_at: i64,
    pub mine: bool,
    pub delivery: Delivery,
    pub attachments: Vec<AttachmentView>,
}

/// What the message list contains: chat rows and the engine's own notes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Line {
    Message(MessageView),
    System { text: String },
}

/// What a conversation is, which drives the icon and the recipient rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// The LAN-wide broadcast channel.
    General,
    /// `dm:<peer_id>`.
    Direct,
    /// A private group, addressed by its id.
    Group,
}

/// A row in the channel sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationView {
    pub key: String,
    pub kind: ChannelKind,
    /// Display name: `#general`, `alice · 12D3…` or the group name.
    pub title: String,
    pub unread: bool,
    pub message_count: usize,
    /// Newest line, truncated; lets a sidebar show a preview without the whole history.
    pub preview: Option<String>,
}

/// A private group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub we_are_member: bool,
}

/// Engine readiness, so a UI can show a sensible state before the first event.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStatus {
    /// Waiting for the user to supply a username.
    #[default]
    Idle,
    Starting,
    Running,
    Failed { error: String },
}

/// Everything a frontend needs to draw one complete frame from scratch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub me: String,
    pub username: String,
    pub status: EngineStatus,
    pub peers: Vec<PeerView>,
    pub conversations: Vec<ConversationView>,
    pub groups: Vec<GroupView>,
    /// Conversation the UI is currently showing.
    pub active: String,
    /// Lines of `active` only; other conversations are represented by their preview.
    pub messages: Vec<Line>,
    /// Messages waiting on at least one acknowledgement.
    pub pending_count: usize,
}

impl Snapshot {
    /// A snapshot for an engine that has not started yet.
    pub fn idle() -> Snapshot {
        Snapshot {
            me: String::new(),
            username: String::new(),
            status: EngineStatus::Idle,
            peers: Vec::new(),
            conversations: Vec::new(),
            groups: Vec::new(),
            active: crate::session::GENERAL.to_string(),
            messages: Vec::new(),
            pending_count: 0,
        }
    }
}

/// One incremental change. Frontends apply these in order instead of re-pulling the
/// whole [`Snapshot`], which keeps a websocket or Tauri event channel cheap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    /// The conversation on screen changed; `messages` replaces the whole list.
    ActiveChanged {
        conversation: ConversationView,
        messages: Vec<Line>,
    },
    /// A message or system line appended to a conversation.
    LineAppended {
        conversation: String,
        line: Box<Line>,
    },
    /// An existing message changed after it was appended, e.g. the worker finished
    /// storing its attachments. Frontends replace the row in place.
    MessageUpdated {
        conversation: String,
        message: MessageView,
    },
    /// A conversation was created or its sidebar fields changed.
    ConversationUpdated {
        conversation: ConversationView,
    },
    /// A peer appeared, changed name or changed online state.
    PeerUpdated {
        peer: PeerView,
    },
    /// A peer is gone (connection dropped without a username to remember).
    PeerRemoved {
        peer_id: String,
    },
    /// Read state of a conversation changed.
    UnreadChanged {
        key: String,
        unread: bool,
    },
    /// Delivery state of one of our messages changed.
    DeliveryChanged {
        message_id: String,
        delivery: Delivery,
    },
    /// A group appeared or its member list changed.
    GroupUpdated {
        group: GroupView,
    },
    /// The engine changed state (starting, running, failed).
    StatusChanged {
        status: EngineStatus,
    },
    /// The number of unacknowledged messages changed.
    PendingCountChanged {
        count: usize,
    },
}

/// What a frontend asks the engine to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Send `body` to the active conversation.
    SendMessage { body: String },
    /// Resolve a name or peer id, open that DM and optionally send one message.
    SendDm { user: String, body: String },
    /// Show a conversation and mark it read.
    OpenConversation { key: String },
    /// Create an empty private group; returns its id in a `GroupUpdated` event.
    CreateGroup { name: String },
    /// Invite a peer we know to a group we belong to.
    InviteToGroup { group: String, user: String },
    /// Stop the swarm, the worker and the session task.
    Quit,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trips_as_json() {
        let snapshot = Snapshot::idle();
        let json = serde_json::to_string(&snapshot).unwrap();
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(snapshot, back);
        assert!(json.contains("\"active\":\"#general\""));
        assert!(json.contains("\"status\":\"idle\""));
    }

    #[test]
    fn events_are_tagged_for_a_typescript_discriminant() {
        let event = UiEvent::UnreadChanged {
            key: "dm:12D3".to_string(),
            unread: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.starts_with("{\"type\":\"unread_changed\""));
    }

    #[test]
    fn actions_deserialize_from_json() {
        let action: Action =
            serde_json::from_str(r#"{"type":"send_message","body":"hello"}"#).unwrap();
        assert_eq!(
            action,
            Action::SendMessage {
                body: "hello".to_string()
            }
        );
    }

    #[test]
    fn line_kind_is_tagged() {
        let line = Line::System {
            text: "! no peers yet".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&line).unwrap(),
            r#"{"kind":"system","text":"! no peers yet"}"#
        );
    }
}
