//! The frontend-facing facade: one object that wires identity, network, database and
//! worker together and speaks only [`view`] types.
//!
//! ```text
//! Action  ──▶  session task  ──▶  Store / Swarm
//! UiEvent ◀──  (state deltas)  ◀──  NetworkEvent / WorkerEvent
//! ```
//!
//! [`State`] is pure: it owns the conversation model and returns the side effects it
//! wants applied. The task loop is the only place that touches `Store` or the network,
//! which keeps the whole domain testable without a swarm or a database.

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fmt,
    path::PathBuf,
    time::Duration,
};

use indexmap::IndexMap;
use libp2p::PeerId;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    task::JoinHandle,
};
use tracing::warn;
use uuid::Uuid;

use crate::{
    database::{now_millis, History},
    identity,
    network::{
        events::display_name,
        protocol::ChatMessage,
        NetworkCommand, NetworkEvent,
    },
    worker::{Store, WorkerEvent},
};

pub mod view;

pub use view::{
    Action, AttachmentView, ChannelKind, ConversationView, Delivery, EngineStatus, GroupView,
    Line, MessageView, PeerView, Snapshot, UiEvent,
};

/// The LAN-wide broadcast channel, present in every session.
pub const GENERAL: &str = "#general";
/// Lines kept per conversation in memory, oldest dropped first.
pub const MAX_LINES: usize = 1000;
/// Characters of the newest line shown in the sidebar.
const PREVIEW_CHARS: usize = 60;

/// Errors a frontend can be handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    Io(String),
    Network(String),
    Database(String),
    /// The session task has already stopped.
    Closed,
    UnknownPeer(String),
    AmbiguousPeer { query: String, matches: Vec<String> },
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Io(error) => write!(f, "{error}"),
            SessionError::Network(error) => write!(f, "network error: {error}"),
            SessionError::Database(error) => write!(f, "database error: {error}"),
            SessionError::Closed => write!(f, "the session has stopped"),
            SessionError::UnknownPeer(query) => write!(f, "no peer named '{query}'"),
            SessionError::AmbiguousPeer { query, matches } => {
                write!(f, "'{query}' matches several peers: {}", matches.join(", "))
            }
        }
    }
}

impl Error for SessionError {}

impl From<std::io::Error> for SessionError {
    fn from(error: std::io::Error) -> Self {
        SessionError::Io(error.to_string())
    }
}

/// Stable hue for a peer: FNV-1a over the base-58 id, the same palette the TUI uses, so a
/// peer keeps its colour across frontends.
pub fn peer_hue(peer_id: &PeerId) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in peer_id.to_string().bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash % 360) as u32
}

/// A new outgoing message from the local user.
pub fn make_message(me: &PeerId, username: &str, channel: String, body: String) -> ChatMessage {
    ChatMessage {
        id: Uuid::new_v4().to_string(),
        from_peer: me.to_string(),
        from_username: username.to_string(),
        channel,
        body,
        created_at: now_millis(),
        outbox_id: None,
        attachments: Vec::new(),
    }
}

fn channel_kind(key: &str) -> ChannelKind {
    if key == GENERAL {
        ChannelKind::General
    } else if key.starts_with("dm:") {
        ChannelKind::Direct
    } else {
        ChannelKind::Group
    }
}

fn truncate(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("");
    let mut end = first_line.len();
    for (index, _) in first_line.char_indices() {
        if index >= PREVIEW_CHARS {
            end = index;
            break;
        }
    }
    let cut = &first_line[..end];
    if cut == first_line {
        cut.to_string()
    } else {
        format!("{cut}…")
    }
}

fn preview_of(line: &Line) -> String {
    match line {
        Line::System { text } => text.clone(),
        Line::Message(message) => {
            if message.mine {
                format!("me: {}", truncate(&message.body))
            } else {
                format!("{}: {}", message.author, truncate(&message.body))
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PeerInfo {
    username: String,
    online: bool,
}

#[derive(Debug, Clone)]
struct GroupInfo {
    id: String,
    name: String,
    members: HashSet<PeerId>,
}

/// What the session task must apply to the outside world after a state change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    RecordIncoming {
        message: ChatMessage,
        conversation: String,
        unread: bool,
    },
    MarkRead {
        key: String,
    },
    SaveOutgoing {
        message: ChatMessage,
        recipients: Vec<PeerId>,
    },
    CreateGroup {
        id: String,
        name: String,
    },
    QueueInvite {
        group_id: String,
        group_name: String,
        invitee: PeerId,
        invitee_label: String,
        existing: Vec<PeerId>,
    },
}

/// The conversation model of a running chat, independent of any UI or I/O.
pub struct State {
    me: PeerId,
    username: String,
    peers: HashMap<PeerId, PeerInfo>,
    conversations: IndexMap<String, Vec<Line>>,
    groups: Vec<GroupInfo>,
    active: String,
    unread: HashSet<String>,
    /// message id -> recipients whose ACK has not arrived.
    pending: HashMap<String, HashSet<PeerId>>,
    seen: HashSet<String>,
    status: EngineStatus,
}

impl State {
    pub fn new(me: PeerId, username: String) -> Self {
        let mut conversations = IndexMap::new();
        conversations.insert(GENERAL.to_string(), Vec::new());
        State {
            me,
            username,
            peers: HashMap::new(),
            conversations,
            groups: Vec::new(),
            active: GENERAL.to_string(),
            unread: HashSet::new(),
            pending: HashMap::new(),
            seen: HashSet::new(),
            status: EngineStatus::Starting,
        }
    }

    pub fn set_status(&mut self, status: EngineStatus) {
        self.status = status;
    }

    // ---------------------------------------------------------------- queries

    pub fn peer_label(&self, peer_id: &PeerId) -> String {
        match self.peers.get(peer_id) {
            Some(peer) => display_name(&peer.username, peer_id),
            None => display_name("unknown", peer_id),
        }
    }

    fn title_for(&self, key: &str) -> String {
        if key == GENERAL {
            return GENERAL.to_string();
        }
        if let Some(value) = key.strip_prefix("dm:") {
            return match value.parse::<PeerId>() {
                Ok(peer_id) => self.peer_label(&peer_id),
                Err(_) => key.to_string(),
            };
        }
        match self.groups.iter().find(|group| group.id == key) {
            Some(group) => group.name.clone(),
            None => key.to_string(),
        }
    }

    pub fn conversation_view(&self, key: &str) -> Option<ConversationView> {
        let lines = self.conversations.get(key)?;
        Some(ConversationView {
            key: key.to_string(),
            kind: channel_kind(key),
            title: self.title_for(key),
            unread: self.unread.contains(key),
            message_count: lines.len(),
            preview: lines.last().map(preview_of),
        })
    }

    pub fn peer_view(&self, peer_id: &PeerId) -> PeerView {
        let info = self.peers.get(peer_id);
        PeerView {
            peer_id: peer_id.to_string(),
            username: info.map(|peer| peer.username.clone()).unwrap_or_default(),
            label: self.peer_label(peer_id),
            online: info.is_some_and(|peer| peer.online),
            hue: peer_hue(peer_id),
        }
    }

    fn sorted_peers(&self) -> Vec<PeerId> {
        let mut peers: Vec<PeerId> = self.peers.keys().copied().collect();
        peers.sort_by_key(|peer| (self.peer_label(peer), peer.to_string()));
        peers
    }

    fn group(&self, group_id: &str) -> Option<&GroupInfo> {
        self.groups.iter().find(|group| group.id == group_id)
    }

    fn group_view(&self, group: &GroupInfo) -> GroupView {
        let mut members: Vec<String> = group.members.iter().map(|peer| peer.to_string()).collect();
        members.sort();
        GroupView {
            id: group.id.clone(),
            name: group.name.clone(),
            members,
            we_are_member: group.members.contains(&self.me),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            me: self.me.to_string(),
            username: self.username.clone(),
            status: self.status.clone(),
            peers: self.sorted_peers().iter().map(|peer| self.peer_view(peer)).collect(),
            conversations: self
                .conversations
                .keys()
                .filter_map(|key| self.conversation_view(key))
                .collect(),
            groups: self
                .groups
                .iter()
                .map(|group| self.group_view(group))
                .collect(),
            active: self.active.clone(),
            messages: self
                .conversations
                .get(&self.active)
                .cloned()
                .unwrap_or_default(),
            pending_count: self.pending.len(),
        }
    }

    /// Who a message in `channel` goes to. Offline peers stay in the list: their rows sit
    /// in the outbox and flush when they come back.
    pub fn recipients_for(&self, channel: &str) -> Vec<PeerId> {
        let mut recipients: Vec<PeerId> = if channel == GENERAL {
            self.peers.keys().copied().collect()
        } else if let Some(value) = channel.strip_prefix("dm:") {
            value.parse::<PeerId>().map(|peer| vec![peer]).unwrap_or_default()
        } else {
            match self.group(channel) {
                Some(group) => group
                    .members
                    .iter()
                    .copied()
                    .filter(|peer| *peer != self.me)
                    .collect(),
                None => Vec::new(),
            }
        };
        recipients.sort_by_key(|peer| peer.to_string());
        recipients
    }

    pub fn resolve_user(&self, query: &str) -> Result<PeerId, SessionError> {
        let query = query.trim();
        if let Ok(peer) = query.parse::<PeerId>() {
            if self.peers.contains_key(&peer) || peer == self.me {
                return Ok(peer);
            }
        }
        let exact: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.username == query)
            .map(|(peer_id, _)| *peer_id)
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0]);
        }
        let matches: Vec<(PeerId, String)> = self
            .peers
            .iter()
            .filter(|(peer_id, peer)| {
                peer.username.starts_with(query) || self.peer_label(peer_id).starts_with(query)
            })
            .map(|(peer_id, peer)| (*peer_id, peer.username.clone()))
            .collect();
        match matches.len() {
            0 => Err(SessionError::UnknownPeer(query.to_string())),
            1 => Ok(matches[0].0),
            _ => Err(SessionError::AmbiguousPeer {
                query: query.to_string(),
                matches: matches
                    .into_iter()
                    .map(|(peer, name)| display_name(&name, &peer))
                    .collect(),
            }),
        }
    }

    pub fn resolve_group(&self, query: &str) -> Result<usize, SessionError> {
        let query = query.trim();
        let matches: Vec<usize> = self
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| group.id == query || group.name == query || group.name.starts_with(query))
            .map(|(index, _)| index)
            .collect();
        match matches.len() {
            0 => Err(SessionError::UnknownPeer(query.to_string())),
            1 => Ok(matches[0]),
            _ => Err(SessionError::AmbiguousPeer {
                query: query.to_string(),
                matches: matches.iter().map(|index| self.groups[*index].name.clone()).collect(),
            }),
        }
    }

    // ------------------------------------------------------------- mutations

    fn ensure_conversation(&mut self, key: &str) -> bool {
        if self.conversations.contains_key(key) {
            return false;
        }
        self.conversations.insert(key.to_string(), Vec::new());
        true
    }

    fn push_line(&mut self, key: &str, line: Line) {
        let lines = self.conversations.entry(key.to_string()).or_default();
        lines.push(line);
        if lines.len() > MAX_LINES {
            let excess = lines.len() - MAX_LINES;
            lines.drain(..excess);
        }
    }

    fn system(&mut self, sink: &broadcast::Sender<UiEvent>, text: impl Into<String>) {
        let key = self.active.clone();
        let text = text.into();
        self.push_line(&key, Line::System { text: text.clone() });
        emit(
            sink,
            UiEvent::LineAppended {
                conversation: key.clone(),
                line: Box::new(Line::System { text }),
            },
        );
        self.emit_conversation(sink, &key);
    }

    fn emit_conversation(&self, sink: &broadcast::Sender<UiEvent>, key: &str) {
        if let Some(view) = self.conversation_view(key) {
            emit(sink, UiEvent::ConversationUpdated { conversation: view });
        }
    }

    fn add_or_update_peer(&mut self, sink: &broadcast::Sender<UiEvent>, peer_id: PeerId, username: &str, online: bool) {
        match self.peers.get_mut(&peer_id) {
            Some(peer) => {
                peer.username = username.to_string();
                peer.online = online;
            }
            None => {
                self.peers.insert(
                    peer_id,
                    PeerInfo {
                        username: username.to_string(),
                        online,
                    },
                );
            }
        }
        emit(sink, UiEvent::PeerUpdated { peer: self.peer_view(&peer_id) });
        // Presence alone is enough to offer the DM channel.
        let dm = format!("dm:{peer_id}");
        if self.ensure_conversation(&dm) {
            self.emit_conversation(sink, &dm);
        }
    }

    fn set_peer_online(&mut self, sink: &broadcast::Sender<UiEvent>, peer_id: PeerId, online: bool) {
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.online = online;
            emit(sink, UiEvent::PeerUpdated { peer: self.peer_view(&peer_id) });
        }
    }

    /// Restore persisted peers, groups, messages, pending rows and unread markers.
    /// Presence is live state: restored peers start offline until announced again.
    pub fn apply_history(&mut self, history: History) {
        for peer in history.peers {
            if peer.is_local {
                continue;
            }
            let Ok(peer_id) = peer.peer_id.parse::<PeerId>() else {
                continue;
            };
            self.peers.insert(
                peer_id,
                PeerInfo {
                    username: peer.username,
                    online: false,
                },
            );
            self.ensure_conversation(&format!("dm:{peer_id}"));
        }
        for group in history.groups {
            let members = group
                .members
                .into_iter()
                .filter_map(|peer| peer.parse::<PeerId>().ok())
                .collect::<HashSet<_>>();
            self.groups.push(GroupInfo {
                id: group.id.clone(),
                name: group.name,
                members,
            });
            self.ensure_conversation(&group.id);
        }
        // Pending ids must be known before messages are rebuilt, because each restored
        // outgoing line carries its delivery state.
        for id in history.pending_message_ids {
            self.pending.entry(id).or_default();
        }
        for message in history.messages {
            if !self.seen.insert(message.id.clone()) {
                continue;
            }
            let mine = message.direction == "out";
            let peer = message.peer_id.parse::<PeerId>().ok();
            let key = if mine {
                message.channel.clone()
            } else if message.channel.starts_with("dm:") {
                match peer {
                    Some(peer) => format!("dm:{peer}"),
                    None => continue,
                }
            } else if message.channel == GENERAL || self.group(&message.channel).is_some() {
                message.channel.clone()
            } else {
                continue;
            };
            let attachments = message
                .attachments
                .into_iter()
                .map(|attachment| AttachmentView {
                    filename: attachment.filename,
                    display_path: attachment.local_path.clone(),
                    open_path: attachment.local_path,
                })
                .collect();
            self.push_line(
                &key,
                Line::Message(MessageView {
                    id: message.id.clone(),
                    author: message.username_snapshot,
                    peer_id: if mine { Some(self.me.to_string()) } else { peer.map(|peer| peer.to_string()) },
                    body: message.body,
                    created_at: message.created_at,
                    mine,
                    delivery: if mine && self.pending.contains_key(&message.id) {
                        Delivery::Pending
                    } else {
                        Delivery::Delivered
                    },
                    attachments,
                }),
            );
        }
        for unread in history.unread {
            if unread.channel != self.active {
                self.unread.insert(unread.channel);
            }
        }
    }

    fn set_message_pending(&mut self, sink: &broadcast::Sender<UiEvent>, message_id: &str, pending: bool) {
        let before = self.pending.len();
        if pending {
            self.pending.entry(message_id.to_string()).or_default();
        } else {
            self.pending.remove(message_id);
        }
        if self.pending.len() != before {
            emit(
                sink,
                UiEvent::DeliveryChanged {
                    message_id: message_id.to_string(),
                    delivery: if pending { Delivery::Pending } else { Delivery::Delivered },
                },
            );
            self.emit_pending_count(sink);
        }
    }

    fn emit_pending_count(&self, sink: &broadcast::Sender<UiEvent>) {
        emit(sink, UiEvent::PendingCountChanged { count: self.pending.len() });
    }

    fn ack(&mut self, sink: &broadcast::Sender<UiEvent>, message_id: &str, peer_id: PeerId) {
        let Some(waiting) = self.pending.get_mut(message_id) else {
            return;
        };
        waiting.remove(&peer_id);
        let settled = waiting.is_empty();
        if settled {
            self.pending.remove(message_id);
        }
        emit(
            sink,
            UiEvent::DeliveryChanged {
                message_id: message_id.to_string(),
                delivery: if settled { Delivery::Delivered } else { Delivery::Pending },
            },
        );
        self.emit_pending_count(sink);
    }

    /// Append an incoming message. Returns the canonical conversation key, or `None` for a
    /// duplicate, an unparseable DM sender, or a group we are not in.
    fn record_incoming(&mut self, message: ChatMessage) -> Option<(String, bool)> {
        if !self.seen.insert(message.id.clone()) {
            return None;
        }
        let peer = message.from_peer.parse::<PeerId>().ok();
        if let Some(peer) = peer {
            self.peers.entry(peer).or_insert(PeerInfo {
                username: message.from_username.clone(),
                online: true,
            });
        }
        let key = if message.channel.starts_with("dm:") {
            match peer {
                Some(peer) => format!("dm:{peer}"),
                None => return None,
            }
        } else if message.channel == GENERAL || self.group(&message.channel).is_some() {
            message.channel.clone()
        } else {
            return None;
        };
        let unread = key != self.active;
        if unread {
            self.unread.insert(key.clone());
        } else {
            self.unread.remove(&key);
        }
        let attachments = message
            .attachments
            .into_iter()
            .map(|attachment| AttachmentView {
                filename: attachment.filename,
                display_path: String::new(),
                open_path: String::new(),
            })
            .collect();
        self.push_line(
            &key,
            Line::Message(MessageView {
                id: message.id,
                author: message.from_username,
                peer_id: peer.map(|peer| peer.to_string()),
                body: message.body,
                created_at: message.created_at,
                mine: false,
                delivery: Delivery::Delivered,
                attachments,
            }),
        );
        Some((key, unread))
    }

    fn activate(&mut self, sink: &broadcast::Sender<UiEvent>, key: &str) -> bool {
        self.ensure_conversation(key);
        self.active = key.to_string();
        self.unread.remove(key);
        let conversation = self
            .conversation_view(key)
            .expect("conversation was just ensured");
        emit(
            sink,
            UiEvent::ActiveChanged {
                messages: conversation_preview_lines(self.conversations.get(key)),
                conversation,
            },
        );
        true
    }

    // ------------------------------------------------------------- transitions

    /// Fold a network event into the state. The caller mirrors it into the `Store` first.
    pub fn on_network_event(
        &mut self,
        event: &NetworkEvent,
        sink: &broadcast::Sender<UiEvent>,
    ) -> Vec<Effect> {
        match event.clone() {
            NetworkEvent::PeerConnected { peer_id, username }
            | NetworkEvent::Presence {
                peer_id,
                username,
                online: true,
            } => self.add_or_update_peer(sink, peer_id, &username, true),
            NetworkEvent::PeerDisconnected { peer_id, username } => match username {
                Some(username) => self.add_or_update_peer(sink, peer_id, &username, false),
                None => {
                    self.peers.remove(&peer_id);
                    emit(sink, UiEvent::PeerRemoved { peer_id: peer_id.to_string() });
                }
            },
            NetworkEvent::Presence {
                peer_id,
                username,
                online: false,
            } => self.add_or_update_peer(sink, peer_id, &username, false),
            NetworkEvent::PeerExpired { peer_id } => self.set_peer_online(sink, peer_id, false),
            NetworkEvent::MessageReceived { message } => {
                let peer = message.from_peer.parse::<PeerId>().ok();
                if let Some(peer) = peer {
                    self.add_or_update_peer(sink, peer, &message.from_username, true);
                }
                let Some((key, unread)) = self.record_incoming(message.clone()) else {
                    return Vec::new();
                };
                emit(
                    sink,
                    UiEvent::LineAppended {
                        conversation: key.clone(),
                        line: Box::new(Line::Message(MessageView {
                            id: message.id.clone(),
                            author: message.from_username.clone(),
                            peer_id: message.from_peer.parse::<PeerId>().ok().map(|peer| peer.to_string()),
                            body: message.body.clone(),
                            created_at: message.created_at,
                            mine: false,
                            delivery: Delivery::Delivered,
                            attachments: message
                                .attachments
                                .iter()
                                .map(|attachment| AttachmentView {
                                    filename: attachment.filename.clone(),
                                    display_path: String::new(),
                                    open_path: String::new(),
                                })
                                .collect(),
                        })),
                    },
                );
                if unread {
                    emit(
                        sink,
                        UiEvent::UnreadChanged {
                            key: key.clone(),
                            unread: true,
                        },
                    );
                }
                self.emit_conversation(sink, &key);
                return vec![Effect::RecordIncoming {
                    message,
                    conversation: key,
                    unread,
                }];
            }
            NetworkEvent::GroupInviteReceived {
                from,
                group_id,
                group_name,
                ..
            } => {
                if from == self.me || group_id.is_empty() {
                    return Vec::new();
                }
                match self.groups.iter_mut().find(|group| group.id == group_id) {
                    Some(group) => {
                        group.members.insert(from);
                    }
                    None => {
                        self.groups.push(GroupInfo {
                            id: group_id.clone(),
                            name: group_name.clone(),
                            members: HashSet::from([self.me, from]),
                        });
                        self.ensure_conversation(&group_id);
                    }
                }
                if let Some(group) = self.group(&group_id) {
                    let view = self.group_view(group);
                    emit(sink, UiEvent::GroupUpdated { group: view });
                }
                self.activate(sink, &group_id);
                let who = self.peer_label(&from);
                self.system(sink, format!("➜ {who} added you to private group '{group_name}'"));
            }
            NetworkEvent::MemberAddedReceived {
                from,
                group_id,
                peer_id,
                username,
                ..
            } => {
                let authorised = self.groups.iter().any(|group| {
                    group.id == group_id
                        && group.members.contains(&self.me)
                        && group.members.contains(&from)
                });
                if !authorised {
                    return Vec::new();
                }
                if let Some(group) = self.groups.iter_mut().find(|group| group.id == group_id) {
                    group.members.insert(peer_id);
                }
                let Some(view) = self.group(&group_id).map(|group| self.group_view(group)) else {
                    return Vec::new();
                };
                let name = view.name.clone();
                emit(sink, UiEvent::GroupUpdated { group: view });
                self.activate(sink, &group_id);
                self.system(
                    sink,
                    format!("➜ {} joined private group '{name}'", display_name(&username, &peer_id)),
                );
            }
            NetworkEvent::MessageAck {
                message_id,
                peer_id,
                ok: true,
                ..
            } => self.ack(sink, &message_id, peer_id),
            NetworkEvent::MessageAck {
                message_id,
                ok: false,
                error,
                ..
            } => {
                let reason = error.unwrap_or_else(|| "delivery failed".to_string());
                self.system(sink, format!("! message {message_id}: {reason} (still pending)"));
            }
            NetworkEvent::Error { message } => self.system(sink, format!("! {message}")),
            NetworkEvent::PeerDiscovered { .. } | NetworkEvent::DeliveryReport { .. } => {}
        }
        Vec::new()
    }

    /// Fold a worker event (outbox results) into the state.
    pub fn on_worker_event(&mut self, event: WorkerEvent, sink: &broadcast::Sender<UiEvent>) {
        match event {
            WorkerEvent::PendingChanged { message_id, pending } => {
                self.set_message_pending(sink, &message_id, pending)
            }
            WorkerEvent::DeliveryFailed { error, .. } => {
                self.system(sink, format!("! delivery failed: {error} (still pending)"));
            }
            WorkerEvent::AttachmentsStored {
                message_id,
                attachments,
            } => {
                let views: Vec<AttachmentView> = attachments
                    .into_iter()
                    .map(|attachment| AttachmentView {
                        filename: attachment.filename,
                        display_path: attachment.local_path.clone(),
                        open_path: attachment.local_path,
                    })
                    .collect();
                for (key, lines) in self.conversations.iter_mut() {
                    for line in lines.iter_mut() {
                        if let Line::Message(message) = line {
                            if message.id == message_id {
                                message.attachments = views.clone();
                                let updated = message.clone();
                                emit(
                                    sink,
                                    UiEvent::MessageUpdated {
                                        conversation: key.clone(),
                                        message: updated,
                                    },
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Apply a frontend action and report the side effects the caller must perform.
    pub fn on_action(&mut self, action: Action, sink: &broadcast::Sender<UiEvent>) -> Vec<Effect> {
        match action {
            Action::SendMessage { body } => {
                let channel = self.active.clone();
                let recipients = self.recipients_for(&channel);
                if recipients.is_empty() {
                    self.system(sink, "No one to send to yet — wait for a peer to come online.");
                    return Vec::new();
                }
                self.send(sink, channel, body, recipients)
            }
            Action::SendDm { user, body } => match self.resolve_user(&user) {
                Ok(peer_id) => {
                    let channel = format!("dm:{peer_id}");
                    self.activate(sink, &channel);
                    if body.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.send(sink, channel, body, vec![peer_id])
                    }
                }
                Err(error) => {
                    self.system(sink, error.to_string());
                    Vec::new()
                }
            },
            Action::OpenConversation { key } => {
                self.activate(sink, &key);
                vec![Effect::MarkRead { key }]
            }
            Action::CreateGroup { name } => {
                let id = Uuid::new_v4().to_string();
                self.groups.push(GroupInfo {
                    id: id.clone(),
                    name: name.clone(),
                    members: HashSet::from([self.me]),
                });
                self.ensure_conversation(&id);
                if let Some(group) = self.group(&id) {
                    let view = self.group_view(group);
                    emit(sink, UiEvent::GroupUpdated { group: view });
                }
                self.emit_conversation(sink, &id);
                self.system(sink, format!("➜ created private group '{name}'"));
                vec![Effect::CreateGroup { id, name }]
            }
            Action::InviteToGroup { group, user } => {
                let group_index = match self.resolve_group(&group) {
                    Ok(index) => index,
                    Err(error) => {
                        self.system(sink, error.to_string());
                        return Vec::new();
                    }
                };
                let peer_id = match self.resolve_user(&user) {
                    Ok(peer) => peer,
                    Err(error) => {
                        self.system(sink, error.to_string());
                        return Vec::new();
                    }
                };
                let group = &self.groups[group_index];
                if !group.members.contains(&self.me) {
                    self.system(sink, "Only a member can invite someone.");
                    return Vec::new();
                }
                let group_id = group.id.clone();
                let group_name = group.name.clone();
                let existing: Vec<PeerId> = {
                    let mut peers: Vec<PeerId> = group.members.iter().copied().collect();
                    peers.sort_by_key(|peer| peer.to_string());
                    peers
                };
                let invitee_label = self.peer_label(&peer_id);
                let effects = vec![Effect::QueueInvite {
                    group_id: group_id.clone(),
                    group_name: group_name.clone(),
                    invitee: peer_id,
                    invitee_label: invitee_label.clone(),
                    existing,
                }];
                self.system(sink, format!("➜ inviting {invitee_label} to '{group_name}'"));
                if let Some(group) = self.groups.iter_mut().find(|group| group.id == group_id) {
                    group.members.insert(peer_id);
                }
                if let Some(view) = self.group(&group_id).map(|group| self.group_view(group)) {
                    emit(sink, UiEvent::GroupUpdated { group: view });
                }
                effects
            }
            Action::Quit => Vec::new(),
        }
    }

    fn send(
        &mut self,
        sink: &broadcast::Sender<UiEvent>,
        channel: String,
        body: String,
        recipients: Vec<PeerId>,
    ) -> Vec<Effect> {
        let message = make_message(&self.me, &self.username, channel.clone(), body);
        let id = message.id.clone();
        self.seen.insert(id.clone());
        self.ensure_conversation(&channel);
        self.push_line(
            &channel,
            Line::Message(MessageView {
                id: id.clone(),
                author: self.username.clone(),
                peer_id: Some(self.me.to_string()),
                body: message.body.clone(),
                created_at: message.created_at,
                mine: true,
                delivery: if recipients.is_empty() {
                    Delivery::Delivered
                } else {
                    Delivery::Pending
                },
                attachments: Vec::new(),
            }),
        );
        self.pending
            .insert(id.clone(), recipients.iter().copied().collect());
        emit(
            sink,
            UiEvent::LineAppended {
                conversation: channel.clone(),
                line: Box::new(Line::Message(MessageView {
                    id: id.clone(),
                    author: self.username.clone(),
                    peer_id: Some(self.me.to_string()),
                    body: message.body.clone(),
                    created_at: message.created_at,
                    mine: true,
                    delivery: Delivery::Pending,
                    attachments: Vec::new(),
                })),
            },
        );
        self.emit_conversation(sink, &channel);
        self.emit_pending_count(sink);
        vec![Effect::SaveOutgoing { message, recipients }]
    }

    /// Report a failure returned by the `Store` after an effect was applied.
    pub fn report_failure(&mut self, sink: &broadcast::Sender<UiEvent>, message_id: Option<&str>, error: &str) {
        if let Some(id) = message_id {
            self.pending.remove(id);
            self.emit_pending_count(sink);
            emit(
                sink,
                UiEvent::DeliveryChanged {
                    message_id: id.to_string(),
                    delivery: Delivery::Delivered,
                },
            );
        }
        self.system(sink, format!("! {error}"));
    }
}

fn conversation_preview_lines(lines: Option<&Vec<Line>>) -> Vec<Line> {
    lines.cloned().unwrap_or_default()
}

fn emit(sink: &broadcast::Sender<UiEvent>, event: UiEvent) {
    // Zero subscribers is normal (no window open yet); a closed channel is not.
    let _ = sink.send(event);
}

enum Command {
    Action(Action),
    Snapshot(oneshot::Sender<Snapshot>),
}

/// A running chat session: the only way a frontend should touch the engine.
#[derive(Debug)]
pub struct Session {
    peer_id: PeerId,
    /// `None` once shutdown started: dropping the last sender ends the session task.
    commands: Option<mpsc::UnboundedSender<Command>>,
    events: broadcast::Sender<UiEvent>,
    network_commands: mpsc::Sender<NetworkCommand>,
    session_task: Option<JoinHandle<()>>,
    network_task: Option<JoinHandle<()>>,
    worker_task: Option<JoinHandle<Result<(), String>>>,
}

impl Session {
    /// Boot the whole engine for `data_dir`: identity, swarm, worker and history.
    pub async fn start(data_dir: PathBuf, username: String) -> Result<Session, SessionError> {
        if username.trim().is_empty() {
            return Err(SessionError::Io("a username is required".to_string()));
        }
        std::fs::create_dir_all(&data_dir)?;
        let keypair = identity::load_or_create_identity(&identity::identity_path(&data_dir))?;
        let (command_tx, command_rx) = mpsc::channel(64);
        let (event_tx, event_rx) = mpsc::channel(128);
        let network = crate::network::spawn(keypair, username.clone(), command_rx, event_tx)
            .map_err(|error| SessionError::Network(error.to_string()))?;
        let me = network.peer_id;

        let (store, worker) = Store::spawn(
            &data_dir.join("chat.db"),
            data_dir.clone(),
            me,
            username.clone(),
            command_tx.clone(),
        )
        .map_err(|error| SessionError::Database(error.to_string()))?;
        let history = store.load_history().await.map_err(SessionError::Database)?;

        let mut state = State::new(me, username.clone());
        state.apply_history(history);
        state.set_status(EngineStatus::Running);

        let (session_tx, session_rx) = mpsc::unbounded_channel();
        let (events_tx, _) = broadcast::channel(512);
        let task = tokio::spawn(run_loop(
            session_rx,
            event_rx,
            worker.events,
            state,
            store,
            events_tx.clone(),
        ));

        tracing::info!(%me, data_dir = %data_dir.display(), "session started");

        Ok(Session {
            peer_id: me,
            commands: Some(session_tx),
            events: events_tx,
            network_commands: command_tx,
            session_task: Some(task),
            network_task: Some(network.task),
            worker_task: Some(worker.task),
        })
    }

    /// The local peer identity, from `identity.key`.
    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    /// Subscribe to state deltas. Each subscriber gets its own cursor.
    pub fn subscribe(&self) -> broadcast::Receiver<UiEvent> {
        self.events.subscribe()
    }

    /// Queue an action; the session task applies it in order.
    pub fn dispatch(&self, action: Action) -> Result<(), SessionError> {
        let commands = self.commands.as_ref().ok_or(SessionError::Closed)?;
        commands
            .send(Command::Action(action))
            .map_err(|_| SessionError::Closed)
    }

    /// The full current state, for the first frame and for reconnects.
    pub async fn snapshot(&self) -> Snapshot {
        let (tx, rx) = oneshot::channel();
        let Some(commands) = self.commands.as_ref() else {
            return Snapshot::idle();
        };
        if commands.send(Command::Snapshot(tx)).is_err() {
            return Snapshot::idle();
        }
        rx.await.unwrap_or_else(|_| Snapshot::idle())
    }

    /// Stop the session task, the swarm and the worker, mirroring `cli_app` shutdown.
    pub async fn shutdown(mut self) {
        // Dropping the last sender makes `run_loop` exit on its next await point.
        self.commands.take();
        let _ = self
            .network_commands
            .send(NetworkCommand::Shutdown)
            .await
            .map_err(|_| warn!("network channel already closed"));
        if let Some(task) = self.session_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        if let Some(task) = self.network_task.take() {
            if tokio::time::timeout(Duration::from_secs(2), task).await.is_err() {
                warn!("network task did not stop within 2 seconds");
            }
        }
        if let Some(task) = self.worker_task.take() {
            if tokio::time::timeout(Duration::from_secs(2), task).await.is_err() {
                warn!("database worker did not stop within 2 seconds");
            }
        }
    }
}

async fn run_loop(
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut network_rx: mpsc::Receiver<NetworkEvent>,
    mut worker_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    mut state: State,
    store: Store,
    events: broadcast::Sender<UiEvent>,
) {
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Snapshot(reply) => {
                        let _ = reply.send(state.snapshot());
                    }
                    Command::Action(action) => {
                        let quit = matches!(action, Action::Quit);
                        let effects = state.on_action(action, &events);
                        apply(&mut state, &store, &events, effects).await;
                        if quit {
                            break;
                        }
                    }
                }
            }
            event = network_rx.recv() => {
                let Some(event) = event else { break };
                store.observe_network_event(&event);
                let effects = state.on_network_event(&event, &events);
                apply(&mut state, &store, &events, effects).await;
            }
            event = worker_rx.recv() => {
                let Some(event) = event else { break };
                state.on_worker_event(event, &events);
            }
        }
    }
}

async fn apply(
    state: &mut State,
    store: &Store,
    events: &broadcast::Sender<UiEvent>,
    effects: Vec<Effect>,
) {
    for effect in effects {
        match effect {
            Effect::RecordIncoming {
                message,
                conversation,
                unread,
            } => store.record_incoming_message(&message, &conversation, unread),
            Effect::MarkRead { key } => store.mark_conversation_read(&key),
            Effect::SaveOutgoing {
                message,
                recipients,
            } => {
                let id = message.id.clone();
                if let Err(error) = store.save_outgoing(message, recipients, Vec::new()).await {
                    state.report_failure(events, Some(&id), &format!("message was not saved: {error}"));
                }
            }
            Effect::CreateGroup { id, name } => {
                if let Err(error) = store.create_group(id, name).await {
                    state.report_failure(events, None, &format!("group was not saved: {error}"));
                }
            }
            Effect::QueueInvite {
                group_id,
                group_name,
                invitee,
                invitee_label,
                existing,
            } => {
                if let Err(error) = store
                    .queue_group_invite(group_id, group_name, invitee, invitee_label, existing)
                    .await
                {
                    state.report_failure(events, None, &format!("invite was not queued: {error}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
