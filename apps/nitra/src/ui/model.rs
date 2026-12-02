//! What the window shows, built from the saved rooms and the room events:
//! each room's connection, participants and presence, which room is
//! selected and which one we are in. Pure: events in, state and effects
//! out, so every case is unit tested; the window only draws it.

use std::collections::HashMap;
use std::time::Instant;

use rooms::{Member, Presence, Role, RoomEvent, RoomKind, Screen};
pub use signaling::Stream;

use super::store::SavedRoom;
use crate::host::Watcher;
use crate::i18n::{Lang, lang, tr};
use crate::room::STOP_GRACE;
use crate::viewer::LiveStats;

/// A video someone shares, by its id: their key for their screen,
/// `key:camera` for their camera (key codes have no colon). Everything that
/// points at one watched video (focus, full screen, numbers, the actions)
/// uses it, so someone's screen and camera are two videos.
pub fn stream_id(key: &str, stream: Stream) -> String {
    match stream {
        Stream::Screen => key.to_owned(),
        Stream::Camera => format!("{key}:camera"),
    }
}

/// The key and stream a [`stream_id`] names.
pub fn split_stream_id(id: &str) -> (&str, Stream) {
    match id.strip_suffix(":camera") {
        Some(key) => (key, Stream::Camera),
        None => (id, Stream::Screen),
    }
}

/// What `presence` shares of `stream`, if it is live.
pub fn shared(presence: &Presence, stream: Stream) -> Option<&Screen> {
    match stream {
        Stream::Screen => presence.screen.as_ref(),
        Stream::Camera => presence.camera.as_ref(),
    }
}

/// A screen or camera live in a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveStream {
    /// Its [`stream_id`].
    pub id: String,
    /// Who shares it (key code) and their name.
    pub key: String,
    pub who: String,
    pub stream: Stream,
    pub screen: Screen,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Connection {
    Connecting,
    Online,
    /// Lost; trying again in this many seconds.
    Reconnecting(u64),
    Ended(String),
}

#[derive(Clone, Debug)]
pub struct RoomState {
    pub id: String,
    pub name: String,
    pub server: String,
    pub connection: Connection,
    pub members: Vec<Member>,
    /// Who has the app open, by key code (only those online).
    pub presence: HashMap<String, Presence>,
    /// The latest still picture of each live screen, by sharer key.
    pub previews: HashMap<String, PreviewImage>,
    /// A friendship (a room of two): its name is the friend's.
    pub friend: bool,
    /// Watched videos the room stopped showing, by [`stream_id`]: kept
    /// live for [`STOP_GRACE`], since a sharer's own link to the room can
    /// drop and come back while their video goes on.
    pub held: HashMap<String, HeldStream>,
}

/// A watched video gone from the room's presence, still shown for a while.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldStream {
    pub key: String,
    pub stream: Stream,
    pub screen: Screen,
    /// When the room stopped showing it (or came back without it).
    pub since: Instant,
}

/// A preview the app turned into a texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewImage {
    /// The texture as Dear ImGui draws it (a shader resource view pointer).
    pub texture: u64,
    pub width: u32,
    pub height: u32,
}

impl RoomState {
    fn new(saved: &SavedRoom) -> Self {
        Self {
            id: saved.id.clone(),
            name: saved.name.clone(),
            server: saved.server.clone(),
            connection: Connection::Connecting,
            members: Vec::new(),
            presence: HashMap::new(),
            previews: HashMap::new(),
            friend: saved.friend,
            held: HashMap::new(),
        }
    }

    /// What `key` shares of `stream` now, by the room's presence.
    fn shared_now(&self, key: &str, stream: Stream) -> Option<&Screen> {
        self.presence.get(key).and_then(|p| shared(p, stream))
    }

    /// The videos to show: the room's presence, plus the held ones it no
    /// longer shows.
    fn shown(&self) -> Vec<(String, Stream, Screen)> {
        let live = self.presence.values().flat_map(|p| {
            [Stream::Screen, Stream::Camera]
                .into_iter()
                .filter_map(move |stream| Some((p.key.clone(), stream, shared(p, stream)?.clone())))
        });
        let held = self
            .held
            .values()
            .filter(|h| self.shared_now(&h.key, h.stream).is_none())
            .map(|h| (h.key.clone(), h.stream, h.screen.clone()));
        live.chain(held).collect()
    }

    /// After an event: holds each watched video (`before`: key, stream and
    /// what the room showed of it) the room stopped showing, and lets go of
    /// those it shows again. A welcome restarts the wait of those still
    /// missing, as the room watch does: the sharer gets the whole grace
    /// once we are back.
    fn hold_missing(
        &mut self,
        before: Vec<(String, Stream, Option<Screen>)>,
        welcome: bool,
        now: Instant,
    ) {
        if matches!(self.connection, Connection::Ended(_)) {
            self.held.clear();
            return;
        }
        for (key, stream, screen) in before {
            let id = stream_id(&key, stream);
            if self.shared_now(&key, stream).is_some() {
                self.held.remove(&id);
            } else if let Some(held) = self.held.get_mut(&id) {
                if welcome {
                    held.since = now;
                }
            } else if let Some(screen) = screen {
                let held = HeldStream {
                    key,
                    stream,
                    screen,
                    since: now,
                };
                self.held.insert(id, held);
            }
        }
    }

    /// Screens live now: (key, name of who shares it, screen), oldest first.
    pub fn live_screens(&self) -> Vec<(String, String, Screen)> {
        let mut screens: Vec<_> = self
            .shown()
            .into_iter()
            .filter(|(_, stream, _)| *stream == Stream::Screen)
            .map(|(key, _, screen)| (key.clone(), self.member_name(&key), screen))
            .collect();
        screens.sort_by_key(|(_, _, s)| s.started_at);
        screens
    }

    /// Screens and cameras live now, each its own video, oldest first.
    pub fn live_streams(&self) -> Vec<LiveStream> {
        let mut streams: Vec<LiveStream> = self
            .shown()
            .into_iter()
            .map(|(key, stream, screen)| LiveStream {
                id: stream_id(&key, stream),
                who: self.member_name(&key),
                key,
                stream,
                screen,
            })
            .collect();
        streams.sort_by(|a, b| {
            a.screen
                .started_at
                .cmp(&b.screen.started_at)
                .then(a.id.cmp(&b.id))
        });
        streams
    }

    pub fn in_room_count(&self) -> usize {
        self.presence.values().filter(|p| p.entered).count()
    }

    pub fn member_name(&self, key: &str) -> String {
        self.members
            .iter()
            .find(|m| m.key == key)
            .map_or_else(|| "?".to_owned(), |m| m.name.clone())
    }

    pub fn role_of(&self, key: &str) -> Option<Role> {
        self.members.iter().find(|m| m.key == key).map(|m| m.role)
    }

    /// Something to watch: a screen or a camera (held ones too).
    pub fn is_live(&self) -> bool {
        !self.held.is_empty()
            || self
                .presence
                .values()
                .any(|p| p.screen.is_some() || p.camera.is_some())
    }
}

/// What the app must do after an event (the model never does I/O).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Save this room's (new) name.
    SaveRoom {
        id: String,
        name: String,
        friend: bool,
    },
    /// Leave this room for good (a friendship the other one ended).
    LeaveRoom(String),
    /// We are out of this room for good: forget it.
    ForgetRoom(String),
    CopyInvite(String),
    Notice(String),
}

pub struct Model {
    /// Our key code, canonical (no dashes).
    pub me: String,
    pub rooms: Vec<RoomState>,
    pub selected: Option<String>,
    /// The room we entered (one at a time).
    pub entered: Option<String>,
    /// What this app shares now (one screen at a time), from the moment it
    /// was picked: the room's presence follows once the host is up.
    pub sharing: Option<LocalShare>,
    /// Our camera, shared beside the screen by a share of its own (never
    /// turned on by itself; off when leaving its room).
    pub camera_share: Option<LocalShare>,
    /// Videos this app watches: screens and cameras, each its own (one per
    /// video and room).
    pub watching: Vec<LocalWatch>,
    /// The watched video shown large (its [`stream_id`]), if any.
    pub focus: Option<String>,
    /// The watched video filling the window (its [`stream_id`]), if any.
    pub fullscreen: Option<String>,
    /// Live numbers of each watched video, by [`stream_id`] (the app
    /// refreshes them before drawing).
    pub watch_stats: HashMap<String, LiveStats>,
    /// Who watches our screen, with the link to each (the app refreshes it).
    pub audience: Vec<Watcher>,
    /// The name others see (from the settings).
    pub my_name: String,
    /// The saved settings (the room panel shows and changes how a share is
    /// sent; the picker shows it).
    pub settings: super::settings::Settings,
    /// The GPU everything runs on, and whether nitra was tested on it.
    pub gpu: Option<crate::hardware::Gpu>,
    /// Our own share's live picture is shown on its card (a video window
    /// the app puts there).
    pub own_preview: bool,
    /// Our camera's live picture is shown on its card likewise.
    pub own_camera_preview: bool,
    /// Viewers' cursors are on in our screen share (off with each new one).
    pub viewer_cursors: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalWatch {
    /// Which watching thread.
    pub id: u64,
    pub room: String,
    /// The sharer's key code (canonical), and which of their videos.
    pub key: String,
    pub stream: Stream,
    pub muted: bool,
    /// The sound's volume in percent.
    pub volume: u8,
    /// The video floats above every other window (out of the app).
    pub floating: bool,
    /// The stream's numbers are shown over the video.
    pub metrics: bool,
}

impl LocalWatch {
    /// The watched video's [`stream_id`].
    pub fn stream_id(&self) -> String {
        stream_id(&self.key, self.stream)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalShare {
    /// Which sharing thread (a stopped one may still report back).
    pub id: u64,
    pub room: String,
    /// What is shared, as the picker named it.
    pub label: String,
}

impl Model {
    pub fn new(me: String, saved: &[SavedRoom]) -> Self {
        Self {
            me,
            rooms: saved.iter().map(RoomState::new).collect(),
            selected: saved.first().map(|r| r.id.clone()),
            entered: None,
            sharing: None,
            camera_share: None,
            watching: Vec::new(),
            focus: None,
            fullscreen: None,
            watch_stats: HashMap::new(),
            audience: Vec::new(),
            my_name: String::new(),
            settings: super::settings::Settings::default(),
            gpu: None,
            own_preview: false,
            own_camera_preview: false,
            viewer_cursors: false,
        }
    }

    pub fn room(&self, id: &str) -> Option<&RoomState> {
        self.rooms.iter().find(|r| r.id == id)
    }

    fn room_mut(&mut self, id: &str) -> Option<&mut RoomState> {
        self.rooms.iter_mut().find(|r| r.id == id)
    }

    pub fn selected_room(&self) -> Option<&RoomState> {
        self.room(self.selected.as_deref()?)
    }

    /// A room we just created or joined: shown and selected at once.
    pub fn add_room(&mut self, saved: &SavedRoom) {
        if self.room(&saved.id).is_none() {
            self.rooms.push(RoomState::new(saved));
        }
        self.selected = Some(saved.id.clone());
    }

    pub fn remove_room(&mut self, id: &str) {
        self.rooms.retain(|r| r.id != id);
        if self.selected.as_deref() == Some(id) {
            self.selected = self.rooms.first().map(|r| r.id.clone());
        }
        if self.entered.as_deref() == Some(id) {
            self.entered = None;
        }
    }

    pub fn apply(&mut self, id: &str, event: RoomEvent) -> Vec<Effect> {
        let mut effects = Vec::new();
        let me = self.me.clone();
        let watched: Vec<(String, Stream)> = self
            .watching
            .iter()
            .filter(|w| w.room == id)
            .map(|w| (w.key.clone(), w.stream))
            .collect();
        let Some(room) = self.room_mut(id) else {
            return effects;
        };
        let before: Vec<(String, Stream, Option<Screen>)> = watched
            .into_iter()
            .map(|(key, stream)| {
                let screen = room.shared_now(&key, stream).cloned();
                (key, stream, screen)
            })
            .collect();
        let welcome = matches!(event, RoomEvent::Connected(_));
        match event {
            RoomEvent::Connected(welcome) => {
                room.connection = Connection::Online;
                room.members = welcome.members;
                room.presence = welcome
                    .presence
                    .into_iter()
                    .filter(|p| p.online)
                    .map(|p| (p.key.clone(), p))
                    .collect();
                let friend = welcome.room.kind == RoomKind::Friend;
                let name = if friend {
                    friend_name(room, &me)
                } else {
                    welcome.room.name
                };
                if (!name.is_empty() && name != room.name) || friend != room.friend {
                    room.friend = friend;
                    if !name.is_empty() {
                        room.name = name;
                    }
                    effects.push(Effect::SaveRoom {
                        id: id.to_owned(),
                        name: room.name.clone(),
                        friend,
                    });
                }
                if friend && welcome.room.ended {
                    effects.push(Effect::Notice(friendship_ended(&room.name)));
                    effects.push(Effect::LeaveRoom(id.to_owned()));
                }
            }
            RoomEvent::MemberJoined(member) => {
                room.members.retain(|m| m.key != member.key);
                room.members.push(member);
                if room.friend {
                    room.name = friend_name(room, &me);
                    effects.push(Effect::SaveRoom {
                        id: id.to_owned(),
                        name: room.name.clone(),
                        friend: true,
                    });
                }
            }
            RoomEvent::FriendEnded(_) => {
                effects.push(Effect::Notice(friendship_ended(&room.name)));
                effects.push(Effect::LeaveRoom(id.to_owned()));
            }
            RoomEvent::MemberLeft(key) | RoomEvent::MemberRemoved { key, .. } => {
                room.members.retain(|m| m.key != key);
                room.presence.remove(&key);
            }
            RoomEvent::OwnerChanged(key) => {
                for member in &mut room.members {
                    member.role = if member.key == key {
                        Role::Owner
                    } else {
                        Role::Member
                    };
                }
            }
            RoomEvent::MemberRenamed { key, name } => {
                if let Some(member) = room.members.iter_mut().find(|m| m.key == key) {
                    member.name = name;
                }
                if room.friend && key != me {
                    room.name = friend_name(room, &me);
                    effects.push(Effect::SaveRoom {
                        id: id.to_owned(),
                        name: room.name.clone(),
                        friend: true,
                    });
                }
            }
            RoomEvent::RoomRenamed(name) => {
                room.name = name.clone();
                effects.push(Effect::SaveRoom {
                    id: id.to_owned(),
                    name,
                    friend: room.friend,
                });
            }
            RoomEvent::Presence(presence) => {
                // A screen that ended takes its preview with it.
                if presence.screen.is_none() {
                    room.previews.remove(&presence.key);
                }
                if presence.online {
                    room.presence.insert(presence.key.clone(), presence);
                } else {
                    room.presence.remove(&presence.key);
                }
            }
            // Opened and turned into a texture by the app (`set_preview`).
            RoomEvent::Preview { .. } => {}
            RoomEvent::InviteCreated { invite, .. } => {
                effects.push(Effect::CopyInvite(invite.text()))
            }
            RoomEvent::ServerError(reason) => effects.push(Effect::Notice(format!(
                "{}: {reason}",
                tr("A sala recusou", "The room refused")
            ))),
            RoomEvent::Disconnected { retry_in, .. } => {
                room.connection = Connection::Reconnecting(retry_in.as_secs().max(1));
                // Unknown while away; the next welcome brings it back.
                room.presence.clear();
                room.previews.clear();
            }
            RoomEvent::Ended { reason } => {
                room.presence.clear();
                room.previews.clear();
                room.connection = Connection::Ended(reason.clone());
                let notice = if reason.contains("(1000") {
                    Some(match lang() {
                        Lang::Pt => format!("Você saiu de \"{}\".", room.name),
                        Lang::En => format!("You left \"{}\".", room.name),
                    })
                } else if reason.contains("(4004") {
                    Some(match lang() {
                        Lang::Pt => format!("Você foi removido de \"{}\".", room.name),
                        Lang::En => format!("You were removed from \"{}\".", room.name),
                    })
                } else if reason.contains("(4003") {
                    Some(match lang() {
                        Lang::Pt => format!(
                            "\"{}\" não aceitou a entrada (convite inválido ou você não é participante).",
                            room.name
                        ),
                        Lang::En => format!(
                            "\"{}\" did not let you in (invalid invite, or you are not a member).",
                            room.name
                        ),
                    })
                } else {
                    None
                };
                if room.friend && reason.contains("(1000") {
                    // We ended the friendship (or followed the other one's
                    // end, already told): nothing more to say.
                    effects.push(Effect::ForgetRoom(id.to_owned()));
                } else if let Some(notice) = notice {
                    effects.push(Effect::Notice(notice));
                    effects.push(Effect::ForgetRoom(id.to_owned()));
                }
            }
            RoomEvent::Signal { .. } | RoomEvent::SignalFailed { .. } => {}
        }
        room.hold_missing(before, welcome, Instant::now());
        effects
    }

    /// Whether `key` is a friend already (a friendship they are in).
    pub fn is_friend(&self, key: &str) -> bool {
        self.rooms_of(true)
            .any(|r| r.members.iter().any(|m| m.key == key))
    }

    /// Rooms of `kind`: friendships, or the others.
    pub fn rooms_of(&self, friends: bool) -> impl Iterator<Item = &RoomState> {
        self.rooms.iter().filter(move |r| r.friend == friends)
    }

    /// Our status for the "you" card.
    /// Keeps `key`'s new preview in `room` (only while their screen is live).
    pub fn set_preview(&mut self, room: &str, key: &str, image: PreviewImage) -> bool {
        let Some(room) = self.room_mut(room) else {
            return false;
        };
        let live = room.presence.get(key).is_some_and(|p| p.screen.is_some());
        if live {
            room.previews.insert(key.to_owned(), image);
        }
        live
    }

    /// Every texture a preview uses (the app frees the others).
    pub fn preview_textures(&self) -> Vec<u64> {
        self.rooms
            .iter()
            .flat_map(|r| r.previews.values().map(|p| p.texture))
            .collect()
    }

    /// Our watch of the video `stream_id` (a screen or a camera) in `room`,
    /// if any.
    pub fn watch_of(&self, room: &str, stream_id: &str) -> Option<&LocalWatch> {
        self.watching
            .iter()
            .find(|w| w.room == room && w.stream_id() == stream_id)
    }

    /// Our watch of the video `stream_id`, in whatever room.
    pub fn watch_by_stream(&self, stream_id: &str) -> Option<&LocalWatch> {
        self.watching.iter().find(|w| w.stream_id() == stream_id)
    }

    pub fn watch_by_stream_mut(&mut self, stream_id: &str) -> Option<&mut LocalWatch> {
        self.watching
            .iter_mut()
            .find(|w| w.stream_id() == stream_id)
    }

    /// Watches whose video is gone from the room (the sharer stopped it or
    /// left): to stop. Someone's screen and camera end apart. A video the
    /// room stopped showing while we watched it is held for [`STOP_GRACE`]
    /// first, counted only while we are in touch with the room (away, we
    /// cannot tell).
    pub fn watches_without_screen(&self, now: Instant) -> Vec<u64> {
        self.watching
            .iter()
            .filter(|w| {
                self.room(&w.room).is_none_or(|room| {
                    if room.shared_now(&w.key, w.stream).is_some() {
                        return false;
                    }
                    room.held.get(&w.stream_id()).is_none_or(|held| {
                        room.connection == Connection::Online
                            && now.saturating_duration_since(held.since) >= STOP_GRACE
                    })
                })
            })
            .map(|w| w.id)
            .collect()
    }

    /// Forgets a watch (stopped or ended), with the focus or full screen on it.
    pub fn forget_watch(&mut self, id: u64) {
        if let Some(index) = self.watching.iter().position(|w| w.id == id) {
            let removed = self.watching.remove(index);
            let watch = removed.stream_id();
            if let Some(room) = self.room_mut(&removed.room) {
                room.held.remove(&watch);
            }
            if self.focus.as_deref() == Some(watch.as_str()) {
                self.focus = None;
            }
            if self.fullscreen.as_deref() == Some(watch.as_str()) {
                self.fullscreen = None;
            }
            self.watch_stats.remove(&watch);
        }
    }

    pub fn my_status(&self) -> String {
        if let Some(share) = &self.sharing
            && let Some(room) = self.room(&share.room)
        {
            return format!("{} {}", sharing_in(room), room.name);
        }
        match self.entered.as_deref().and_then(|id| self.room(id)) {
            Some(room) => {
                let sharing = room
                    .presence
                    .get(&self.me)
                    .is_some_and(|p| p.screen.is_some());
                if sharing {
                    format!("{} {}", sharing_in(room), room.name)
                } else if room.friend {
                    format!("{} {}", tr("Com", "With"), room.name)
                } else {
                    format!("{} {}", tr("Na sala", "In"), room.name)
                }
            }
            None => tr("Fora de sala", "Not in a room").to_owned(),
        }
    }
}

/// "Sharing in" a room, "sharing with" a friend.
fn sharing_in(room: &RoomState) -> &'static str {
    if room.friend {
        tr("Transmitindo para", "Sharing with")
    } else {
        tr("Transmitindo em", "Sharing in")
    }
}

/// A friendship's name: the friend's, or "pending" until they join.
fn friend_name(room: &RoomState, me: &str) -> String {
    room.members.iter().find(|m| m.key != me).map_or_else(
        || tr("Convite pendente", "Pending invite").to_owned(),
        |m| m.name.clone(),
    )
}

/// "Ana ended the friendship."
fn friendship_ended(name: &str) -> String {
    match lang() {
        Lang::Pt => format!("{name} desfez a amizade."),
        Lang::En => format!("{name} ended the friendship."),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rooms::{RoomInvite, ScreenInfo, ScreenKind, Welcome};

    use super::*;

    const ME: &str = "me";

    fn saved(id: &str, name: &str) -> SavedRoom {
        SavedRoom {
            id: id.into(),
            name: name.into(),
            server: "wss://s".into(),
            friend: false,
        }
    }

    fn member(key: &str, name: &str, role: Role) -> Member {
        Member {
            key: key.into(),
            name: name.into(),
            role,
            joined_at: 1,
        }
    }

    fn presence(key: &str, entered: bool, screen: Option<&str>) -> Presence {
        Presence {
            key: key.into(),
            online: true,
            entered,
            screen: screen.map(|name| Screen {
                info: ScreenInfo {
                    kind: ScreenKind::Window,
                    name: name.into(),
                    width: 1920,
                    height: 1080,
                    fps: 60,
                },
                started_at: 5,
            }),
            camera: None,
        }
    }

    fn welcome(name: &str) -> RoomEvent {
        RoomEvent::Connected(Welcome {
            room: rooms::protocol::RoomInfo {
                name: name.into(),
                ..Default::default()
            },
            you: member(ME, "Eu", Role::Owner),
            members: vec![
                member(ME, "Eu", Role::Owner),
                member("ana", "Ana", Role::Member),
            ],
            presence: vec![
                presence(ME, false, None),
                presence("ana", true, Some("Valorant")),
            ],
        })
    }

    fn model() -> Model {
        Model::new(ME.into(), &[saved("r1", "Sexta"), saved("r2", "Trabalho")])
    }

    #[test]
    fn a_picked_share_shows_at_once() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.entered = Some("r1".into());
        assert_eq!(m.my_status(), "Na sala Sexta");
        // Picked: the status says so before the room's presence catches up.
        m.sharing = Some(LocalShare {
            id: 1,
            room: "r1".into(),
            label: "Tela 1 · 1920×1080".into(),
        });
        assert_eq!(m.my_status(), "Transmitindo em Sexta");
        m.sharing = None;
        assert_eq!(m.my_status(), "Na sala Sexta");
    }

    #[test]
    fn a_new_name_shows_at_once() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.apply(
            "r1",
            RoomEvent::MemberRenamed {
                key: "ana".into(),
                name: "Ana Paula".into(),
            },
        );
        assert_eq!(m.room("r1").unwrap().member_name("ana"), "Ana Paula");
    }

    #[test]
    fn a_preview_lives_as_long_as_its_screen() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        let image = PreviewImage {
            texture: 42,
            width: 320,
            height: 180,
        };
        // Ana shares (welcome): kept. Nobody else: refused.
        assert!(m.set_preview("r1", "ana", image));
        assert!(!m.set_preview("r1", ME, image), "not sharing");
        assert_eq!(m.preview_textures(), vec![42]);
        // Her screen ends: the preview goes, and its texture can be freed.
        m.room_mut("r1")
            .unwrap()
            .presence
            .get_mut("ana")
            .unwrap()
            .screen = None;
        let stopped = m.room("r1").unwrap().presence["ana"].clone();
        m.apply("r1", RoomEvent::Presence(stopped));
        assert!(m.preview_textures().is_empty());
        // A lost connection forgets them too.
        m.apply("r1", welcome("Sexta"));
        assert!(m.set_preview("r1", "ana", image));
        m.apply(
            "r1",
            RoomEvent::Disconnected {
                reason: "test".into(),
                retry_in: Duration::from_secs(1),
            },
        );
        assert!(m.preview_textures().is_empty());
    }

    #[test]
    fn a_watch_stops_when_its_screen_is_gone() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.watching.push(LocalWatch {
            id: 7,
            room: "r1".into(),
            key: "ana".into(),
            stream: Stream::Screen,
            muted: false,
            volume: 100,
            floating: false,
            metrics: false,
        });
        m.focus = Some("ana".into());
        m.fullscreen = Some("ana".into());
        assert!(m.watch_of("r1", "ana").is_some());
        // Ana is sharing: nothing to stop.
        assert!(m.watches_without_screen(Instant::now()).is_empty());
        // The room says she stopped: her card stays for the grace, then the
        // watch goes, with the focus and full screen.
        m.apply("r1", RoomEvent::Presence(presence("ana", true, None)));
        let start = Instant::now();
        let room = m.room("r1").unwrap();
        assert_eq!(room.live_screens().len(), 1, "held");
        assert_eq!(room.live_streams()[0].id, "ana");
        assert!(m.watches_without_screen(start).is_empty());
        let late = start + STOP_GRACE;
        assert_eq!(m.watches_without_screen(late), vec![7]);
        m.forget_watch(7);
        assert!(m.watching.is_empty() && m.focus.is_none() && m.fullscreen.is_none());
        assert!(m.room("r1").unwrap().held.is_empty());
        assert!(m.room("r1").unwrap().live_screens().is_empty());
    }

    #[test]
    fn a_room_blink_keeps_the_watch() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.watching.push(LocalWatch {
            id: 7,
            room: "r1".into(),
            key: "ana".into(),
            stream: Stream::Screen,
            muted: false,
            volume: 100,
            floating: false,
            metrics: false,
        });
        // Her link to the room drops (offline), comes back without the
        // screen, then shares it again: what the room said in the friend's
        // report, all within a couple of seconds.
        let mut offline = presence("ana", false, None);
        offline.online = false;
        m.apply("r1", RoomEvent::Presence(offline));
        m.apply("r1", RoomEvent::Presence(presence("ana", true, None)));
        assert!(m.room("r1").unwrap().held.contains_key("ana"));
        m.apply(
            "r1",
            RoomEvent::Presence(presence("ana", true, Some("Valorant"))),
        );
        assert!(m.room("r1").unwrap().held.is_empty());
        let late = Instant::now() + STOP_GRACE * 2;
        assert!(m.watches_without_screen(late).is_empty());
        // Our own link drops: nothing stops while away, however long.
        m.apply(
            "r1",
            RoomEvent::Disconnected {
                reason: "test".into(),
                retry_in: Duration::from_secs(1),
            },
        );
        assert_eq!(m.room("r1").unwrap().live_screens().len(), 1, "held");
        assert!(m.watches_without_screen(late).is_empty());
        // Back, and she is still sharing: let go.
        m.apply("r1", welcome("Sexta"));
        assert!(m.room("r1").unwrap().held.is_empty());
        // Back without her screen: the grace starts at the welcome.
        m.apply(
            "r1",
            RoomEvent::Disconnected {
                reason: "test".into(),
                retry_in: Duration::from_secs(1),
            },
        );
        let RoomEvent::Connected(mut back) = welcome("Sexta") else {
            unreachable!()
        };
        back.presence.retain(|p| p.key != "ana");
        let welcomed = Instant::now();
        m.apply("r1", RoomEvent::Connected(back));
        assert!(m.room("r1").unwrap().held["ana"].since >= welcomed);
        assert_eq!(m.watches_without_screen(welcomed + STOP_GRACE * 2), vec![7]);
        // Leaving the room ends the watch at once.
        m.apply(
            "r1",
            RoomEvent::Ended {
                reason: "(1000) bye".into(),
            },
        );
        assert!(m.room("r1").is_none_or(|r| r.held.is_empty()));
        assert_eq!(m.watches_without_screen(welcomed), vec![7]);
    }

    #[test]
    fn screen_and_camera_are_two_videos_watched_and_ended_apart() {
        assert_eq!(stream_id("ana", Stream::Screen), "ana");
        assert_eq!(stream_id("ana", Stream::Camera), "ana:camera");
        assert_eq!(split_stream_id("ana:camera"), ("ana", Stream::Camera));
        assert_eq!(split_stream_id("ana"), ("ana", Stream::Screen));
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        // Ana shares her screen, then turns her camera on.
        let mut both = presence("ana", true, Some("Valorant"));
        both.camera = Some(Screen {
            info: ScreenInfo {
                kind: ScreenKind::Camera,
                name: "Iriun Webcam".into(),
                width: 1280,
                height: 720,
                fps: 30,
            },
            started_at: 9,
        });
        m.apply("r1", RoomEvent::Presence(both.clone()));
        let live = m.room("r1").unwrap().live_streams();
        let ids: Vec<&str> = live.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["ana", "ana:camera"]);
        assert_eq!(live[1].stream, Stream::Camera);
        assert_eq!(live[1].who, "Ana");
        // Only the screen counts as a screen (the room list, the counts).
        assert_eq!(m.room("r1").unwrap().live_screens().len(), 1);
        // Both watched at once.
        for (id, stream) in [(1, Stream::Screen), (2, Stream::Camera)] {
            m.watching.push(LocalWatch {
                id,
                room: "r1".into(),
                key: "ana".into(),
                stream,
                muted: false,
                volume: 100,
                floating: false,
                metrics: false,
            });
        }
        assert_eq!(m.watch_of("r1", "ana:camera").map(|w| w.id), Some(2));
        assert_eq!(m.watch_by_stream("ana").map(|w| w.id), Some(1));
        m.focus = Some("ana:camera".into());
        // The camera goes off: only its watch stops, the screen stays.
        both.camera = None;
        m.apply("r1", RoomEvent::Presence(both));
        let late = Instant::now() + STOP_GRACE;
        assert_eq!(m.watches_without_screen(late), vec![2]);
        m.forget_watch(2);
        assert!(m.focus.is_none());
        assert_eq!(m.watching.len(), 1);
        assert!(m.watches_without_screen(Instant::now()).is_empty());
        // A camera alone makes the room live too (the list, the badge); the
        // screen, no longer watched, is not held.
        m.forget_watch(1);
        let mut camera_only = presence("ana", true, None);
        camera_only.camera = Some(live[1].screen.clone());
        m.apply("r1", RoomEvent::Presence(camera_only));
        assert!(m.room("r1").unwrap().is_live());
        assert!(m.room("r1").unwrap().live_screens().is_empty());
    }

    #[test]
    fn saved_rooms_show_before_the_network() {
        let m = model();
        assert_eq!(m.rooms.len(), 2);
        assert_eq!(m.selected.as_deref(), Some("r1"));
        assert_eq!(m.rooms[0].connection, Connection::Connecting);
        assert_eq!(m.my_status(), "Fora de sala");
    }

    #[test]
    fn welcome_fills_the_room_and_a_new_name_is_saved() {
        let mut m = model();
        let effects = m.apply("r1", welcome("Sexta à noite"));
        assert_eq!(
            effects,
            vec![Effect::SaveRoom {
                id: "r1".into(),
                name: "Sexta à noite".into(),
                friend: false
            }]
        );
        let room = m.room("r1").unwrap();
        assert_eq!(room.connection, Connection::Online);
        assert_eq!(room.members.len(), 2);
        assert_eq!(room.in_room_count(), 1);
        let live = room.live_screens();
        assert_eq!(live.len(), 1);
        assert_eq!(
            (live[0].1.as_str(), live[0].2.info.name.as_str()),
            ("Ana", "Valorant")
        );
        assert!(
            m.apply("r1", welcome("Sexta à noite")).is_empty(),
            "same name: nothing to save"
        );
    }

    #[test]
    fn presence_changes_and_departures_update_the_room() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.apply(
            "r1",
            RoomEvent::Presence(Presence {
                online: false,
                ..presence("ana", false, None)
            }),
        );
        assert!(!m.room("r1").unwrap().is_live());
        m.apply(
            "r1",
            RoomEvent::MemberJoined(member("bia", "Bia", Role::Member)),
        );
        m.apply(
            "r1",
            RoomEvent::Presence(presence("bia", true, Some("Monitor 1"))),
        );
        assert_eq!(m.room("r1").unwrap().live_screens()[0].1, "Bia");
        m.apply(
            "r1",
            RoomEvent::MemberRemoved {
                key: "bia".into(),
                by: ME.into(),
            },
        );
        let room = m.room("r1").unwrap();
        assert!(room.presence.is_empty() || !room.presence.contains_key("bia"));
        assert_eq!(room.members.len(), 2);
    }

    #[test]
    fn owner_changes_and_renames_are_followed() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.apply("r1", RoomEvent::OwnerChanged("ana".into()));
        let room = m.room("r1").unwrap();
        assert_eq!(
            (room.role_of("ana"), room.role_of(ME)),
            (Some(Role::Owner), Some(Role::Member))
        );
        let effects = m.apply("r1", RoomEvent::RoomRenamed("Domingo".into()));
        assert_eq!(
            effects,
            vec![Effect::SaveRoom {
                id: "r1".into(),
                name: "Domingo".into(),
                friend: false
            }]
        );
        assert_eq!(m.room("r1").unwrap().name, "Domingo");
    }

    #[test]
    fn reconnecting_hides_stale_presence() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.apply(
            "r1",
            RoomEvent::Disconnected {
                reason: "x".into(),
                retry_in: Duration::from_millis(1500),
            },
        );
        let room = m.room("r1").unwrap();
        assert_eq!(room.connection, Connection::Reconnecting(1));
        assert!(room.presence.is_empty());
    }

    #[test]
    fn refusals_forget_the_room_with_a_notice() {
        for (code, words) in [
            ("1000", "saiu"),
            ("4004", "removido"),
            ("4003", "não aceitou"),
        ] {
            let mut m = model();
            let effects = m.apply(
                "r2",
                RoomEvent::Ended {
                    reason: format!("closed by the room ({code} x)"),
                },
            );
            assert!(
                matches!(&effects[0], Effect::Notice(n) if n.contains(words)),
                "{effects:?}"
            );
            assert_eq!(effects[1], Effect::ForgetRoom("r2".into()));
        }
        let mut m = model();
        assert!(
            m.apply(
                "r2",
                RoomEvent::Ended {
                    reason: "stopped".into()
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn invites_are_copied_and_refusals_shown() {
        let mut m = model();
        let invite = RoomInvite {
            room: "a".repeat(26),
            token: "b".repeat(26),
        };
        let effects = m.apply(
            "r1",
            RoomEvent::InviteCreated {
                invite: invite.clone(),
                expires_at: 0,
                uses_left: 5,
            },
        );
        assert_eq!(effects, vec![Effect::CopyInvite(invite.text())]);
        let effects = m.apply(
            "r1",
            RoomEvent::ServerError("only the owner can rename the room".into()),
        );
        assert!(matches!(&effects[0], Effect::Notice(n) if n.contains("only the owner")));
    }

    #[test]
    fn rooms_are_added_selected_and_removed() {
        let mut m = model();
        m.add_room(&saved("r3", "Nova"));
        assert_eq!(m.selected.as_deref(), Some("r3"));
        m.entered = Some("r3".into());
        assert_eq!(m.my_status(), "Na sala Nova");
        m.remove_room("r3");
        assert_eq!(
            (m.selected.as_deref(), m.entered.as_deref()),
            (Some("r1"), None)
        );
        assert!(m.apply("unknown", welcome("x")).is_empty());
    }

    #[test]
    fn my_status_says_when_i_share() {
        let mut m = model();
        m.apply("r1", welcome("Sexta"));
        m.entered = Some("r1".into());
        m.apply(
            "r1",
            RoomEvent::Presence(presence(ME, true, Some("Monitor 1"))),
        );
        assert_eq!(m.my_status(), "Transmitindo em Sexta");
    }

    fn friend_welcome(members: Vec<Member>, ended: bool) -> RoomEvent {
        RoomEvent::Connected(Welcome {
            room: rooms::protocol::RoomInfo {
                name: "friend".into(),
                kind: RoomKind::Friend,
                ended,
            },
            you: member(ME, "Eu", Role::Owner),
            members,
            presence: Vec::new(),
        })
    }

    #[test]
    fn a_friendship_is_named_after_the_friend_and_listed_apart() {
        let mut m = Model::new(ME.into(), &[saved("r1", "Sexta")]);
        m.add_room(&SavedRoom {
            friend: true,
            ..saved("f1", "Convite pendente")
        });
        // Only us so far: still pending (nothing new to save).
        let effects = m.apply(
            "f1",
            friend_welcome(vec![member(ME, "Eu", Role::Owner)], false),
        );
        assert!(effects.is_empty(), "{effects:?}");
        // The friend joins: the friendship takes their name.
        let effects = m.apply(
            "f1",
            RoomEvent::MemberJoined(member("ana", "Ana", Role::Member)),
        );
        assert_eq!(
            effects,
            vec![Effect::SaveRoom {
                id: "f1".into(),
                name: "Ana".into(),
                friend: true
            }]
        );
        let effects = m.apply(
            "f1",
            RoomEvent::MemberRenamed {
                key: "ana".into(),
                name: "Ana B.".into(),
            },
        );
        assert!(matches!(&effects[0], Effect::SaveRoom { name, .. } if name == "Ana B."));
        let friends: Vec<&str> = m.rooms_of(true).map(|r| r.id.as_str()).collect();
        let rooms: Vec<&str> = m.rooms_of(false).map(|r| r.id.as_str()).collect();
        assert_eq!((friends, rooms), (vec!["f1"], vec!["r1"]));
    }

    #[test]
    fn a_friendship_joined_by_invite_is_saved_as_one() {
        let mut m = Model::new(ME.into(), &[saved("f1", "Entrando…")]);
        let effects = m.apply(
            "f1",
            friend_welcome(
                vec![
                    member("ana", "Ana", Role::Owner),
                    member(ME, "Eu", Role::Member),
                ],
                false,
            ),
        );
        assert_eq!(
            effects,
            vec![Effect::SaveRoom {
                id: "f1".into(),
                name: "Ana".into(),
                friend: true
            }]
        );
        assert!(m.room("f1").unwrap().friend);
    }

    #[test]
    fn an_ended_friendship_is_told_and_left() {
        let mut m = Model::new(ME.into(), &[]);
        m.add_room(&SavedRoom {
            friend: true,
            ..saved("f1", "Ana")
        });
        let members = vec![
            member("ana", "Ana", Role::Owner),
            member(ME, "Eu", Role::Member),
        ];
        m.apply("f1", friend_welcome(members.clone(), false));
        let effects = m.apply("f1", RoomEvent::FriendEnded("ana".into()));
        assert_eq!(
            effects,
            vec![
                Effect::Notice("Ana desfez a amizade.".into()),
                Effect::LeaveRoom("f1".into())
            ]
        );
        // Ended while we were away: told on the way in.
        let effects = m.apply("f1", friend_welcome(members, true));
        assert!(
            effects.contains(&Effect::LeaveRoom("f1".into())),
            "{effects:?}"
        );
        // Our own leave: forgotten without another notice.
        let effects = m.apply(
            "f1",
            RoomEvent::Ended {
                reason: "the room closed the connection (1000 left the room)".into(),
            },
        );
        assert_eq!(effects, vec![Effect::ForgetRoom("f1".into())]);
    }
}
