//! Signaling through a room (the room server in `worker/`): the host shows
//! its screen in the room and answers offers relayed by it; a viewer sends
//! its offer to the host through the room. Offers, answers and goodbyes are
//! the same signed envelopes as local and manual signaling: the room relays
//! them and cannot change or forge them. Media goes directly between the PCs.

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use identity::{Identity, PublicKey};
use rooms::{Command, Join, RoomClient, RoomConfig, RoomEvent, RoomInvite, ScreenInfo, ScreenKind};
use signaling::signed::{self, Envelope, Trust, Verifier};
use signaling::{Message, Stream};
use transport::ViewerSession;
use transport::gather::NetworkConfig;

use crate::profile::Profile;

/// How long a viewer waits to sign in and for the host's answer.
const WATCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Room invites made by `--room-invite`: one hour, five uses.
const INVITE_TTL_SECS: u32 = 3600;
const INVITE_USES: u32 = 5;

#[derive(Clone, Debug)]
pub struct RoomArgs {
    /// `ws://` or `wss://` origin of the room server.
    pub server: String,
    pub room: String,
    pub join: Join,
    /// Host: also create an invite (printed and copied to the clipboard).
    pub invite: bool,
}

impl RoomArgs {
    fn config(&self, name: &str) -> RoomConfig {
        RoomConfig {
            server: self.server.clone(),
            room: self.room.clone(),
            name: name.to_owned(),
            join: self.join.clone(),
        }
    }
}

/// Which of our streams `shared` is: a camera, or the screen.
fn stream_of(shared: &ScreenInfo) -> Stream {
    if shared.kind == ScreenKind::Camera {
        Stream::Camera
    } else {
        Stream::Screen
    }
}

/// What tells the room we share `shared`.
fn announce(shared: &ScreenInfo) -> Command {
    match stream_of(shared) {
        Stream::Camera => Command::StartCamera(shared.clone()),
        Stream::Screen => Command::StartScreen(shared.clone()),
    }
}

/// The host's side, on a thread of its own until `stop`: shows `screen` (or
/// a camera, by its kind) in
/// the room and answers the offers of room participants. `accept` turns an
/// offer (SDP, viewer name, viewer key) into our answer SDP; `left` is told
/// when a viewer says goodbye.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    identity: Arc<Identity>,
    name: String,
    mut screen: ScreenInfo,
    args: RoomArgs,
    stop: Arc<AtomicBool>,
    previews: Previews,
    switched: Receiver<ScreenInfo>,
    mut accept: impl FnMut(String, String, PublicKey) -> Result<String, String> + Send + 'static,
    mut left: impl FnMut(PublicKey) + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("room".into())
        .spawn(move || {
            use windows::Win32::System::Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
            };
            // SAFETY: joins the MTA for this thread (previews use WIC);
            // balanced at the end of the thread.
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            let (client, events) = RoomClient::start(args.config(&name), Arc::clone(&identity));
            let mut verifier = Verifier::new(*identity.public_key(), Trust::Anyone);
            let mut members: HashSet<PublicKey> = HashSet::new();
            let mut online: HashSet<String> = HashSet::new();
            let mut announced = false;
            let stream = stream_of(&screen);
            while !stop.load(Ordering::Relaxed) {
                // Pictures the host took: JPEG, sealed for everyone else, sent.
                while let Ok(picture) = previews.pictures.try_recv() {
                    send_preview(&client, &identity, &args.room, &members, &picture);
                }
                // Another source is shared: the room shows its name and size
                // (a new start replaces the screen; viewers stay connected).
                while let Ok(next) = switched.try_recv() {
                    screen = next;
                    if announced {
                        let _ = client.send(announce(&screen));
                    }
                }
                let event = match events.recv_timeout(Duration::from_millis(200)) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                match event {
                    RoomEvent::Connected(welcome) => {
                        members = welcome
                            .members
                            .iter()
                            .filter_map(|m| m.key.parse().ok())
                            .collect();
                        online = welcome
                            .presence
                            .iter()
                            .filter(|p| p.online)
                            .map(|p| p.key.clone())
                            .collect();
                        if !announced {
                            announced = true;
                            println!(
                                "room {} ({:?}): in as {:?}, {} participant(s); sharing {:?}",
                                args.room,
                                welcome.room.name,
                                welcome.you.role,
                                members.len(),
                                screen.name
                            );
                            let _ = client.send(announce(&screen));
                            if args.invite {
                                let _ = client.send(Command::CreateInvite {
                                    ttl_secs: INVITE_TTL_SECS,
                                    max_uses: INVITE_USES,
                                });
                            }
                        }
                    }
                    RoomEvent::MemberJoined(member) => {
                        members.extend(member.key.parse::<PublicKey>().ok());
                    }
                    RoomEvent::MemberLeft(key) | RoomEvent::MemberRemoved { key, .. } => {
                        if let Ok(key) = key.parse::<PublicKey>() {
                            members.remove(&key);
                        }
                    }
                    RoomEvent::InviteCreated { invite, .. } => share_invite(&invite),
                    RoomEvent::Signal { from, envelope } => {
                        if !members.contains(&from) {
                            tracing::warn!(%from, "signal from someone not in the room; ignored");
                            continue;
                        }
                        let opened = match open(&mut verifier, &from, &envelope) {
                            Ok(opened) => opened,
                            Err(error) => {
                                tracing::warn!(%from, %error, "signal refused");
                                continue;
                            }
                        };
                        match opened.message {
                            // Another of our streams (we share the other one
                            // from another connection): not ours to answer.
                            Message::Offer { stream: theirs, .. }
                            | Message::Bye { stream: theirs, .. }
                                if theirs != stream => {}
                            Message::Offer { sdp, profile, .. } => {
                                let reply = match accept(sdp, profile, from) {
                                    Ok(answer) => Message::Answer {
                                        sdp: answer,
                                        profile: name.clone(),
                                    },
                                    Err(reason) => Message::Bye { reason, stream },
                                };
                                send_sealed(&client, &identity, &from, reply, Some(&opened.nonce));
                            }
                            Message::Bye { .. } => left(from),
                            Message::Answer { .. } => {}
                        }
                    }
                    RoomEvent::SignalFailed { to, reason } => {
                        tracing::info!(%to, %reason, "signal not delivered")
                    }
                    RoomEvent::Disconnected { reason, retry_in } => {
                        println!(
                            "room: connection lost ({reason}); retrying in {:.0} s",
                            retry_in.as_secs_f64()
                        );
                    }
                    RoomEvent::Ended { reason } => {
                        println!("room: {reason}");
                        break;
                    }
                    RoomEvent::Presence(presence) => {
                        // Someone just came online: they have no preview of
                        // ours yet (the room keeps none), so a fresh one is due.
                        let me = identity.public_key().to_string().replace('-', "");
                        if !presence.online {
                            online.remove(&presence.key);
                        } else if presence.key != me && online.insert(presence.key.clone()) {
                            previews.wanted.store(true, Ordering::Relaxed);
                        }
                    }
                    RoomEvent::Preview { .. }
                    | RoomEvent::MemberRenamed { .. }
                    | RoomEvent::OwnerChanged(_)
                    | RoomEvent::RoomRenamed(_)
                    | RoomEvent::ServerError(_)
                    | RoomEvent::FriendEnded(_) => {}
                }
            }
            client.stop();
            if com {
                // SAFETY: balances the call above, after every WIC object is gone.
                unsafe { CoUninitialize() };
            }
        })
}

/// What the host's room thread needs for previews: the small pictures the
/// host takes, and a flag it raises when a fresh one is due (someone came
/// online).
pub struct Previews {
    pub pictures: Receiver<gpu::convert::Nv12Image>,
    pub wanted: Arc<AtomicBool>,
}

/// Turns `picture` into a JPEG, seals it for every other participant and
/// sends it to the room (on this thread, off the media path).
fn send_preview(
    client: &RoomClient,
    identity: &Identity,
    room: &str,
    members: &HashSet<PublicKey>,
    picture: &gpu::convert::Nv12Image,
) {
    let recipients: Vec<PublicKey> = members
        .iter()
        .filter(|k| *k != identity.public_key())
        .copied()
        .collect();
    if recipients.is_empty() {
        return;
    }
    let started = Instant::now();
    let bgr = crate::preview::bgr_from_nv12(picture);
    let sealed = crate::preview::jpeg_from_bgr(picture.width, picture.height, &bgr)
        .and_then(|jpeg| crate::preview::seal_for_room(identity, room, &recipients, &jpeg));
    match sealed {
        Ok(data) => {
            tracing::info!(
                bytes = data.len(),
                recipients = recipients.len(),
                made_us = started.elapsed().as_micros() as u64,
                "preview sent"
            );
            let _ = client.send(Command::Preview(data));
        }
        Err(error) => tracing::warn!(%error, "preview not made"),
    }
}

/// Checks a relayed envelope: correctly signed, for us, fresh, and signed by
/// the participant the room says sent it.
fn open(
    verifier: &mut Verifier,
    from: &PublicKey,
    envelope: &str,
) -> Result<signed::Opened, String> {
    let envelope: Envelope =
        serde_json::from_str(envelope).map_err(|e| format!("not an envelope: {e}"))?;
    let opened = verifier
        .open(&envelope, signed::now())
        .map_err(|e| e.to_string())?;
    if opened.from != *from {
        return Err(format!(
            "signed by {} but relayed as from {from}",
            opened.from
        ));
    }
    Ok(opened)
}

fn send_sealed(
    client: &RoomClient,
    identity: &Identity,
    to: &PublicKey,
    message: Message,
    reply_to: Option<&str>,
) -> Option<String> {
    let (envelope, nonce) = match signed::seal(identity, to, message, reply_to, signed::now()) {
        Ok(sealed) => sealed,
        Err(error) => {
            tracing::warn!(%error, "sealing failed");
            return None;
        }
    };
    let envelope = serde_json::to_string(&envelope).expect("envelopes serialize");
    client
        .send(Command::Signal { to: *to, envelope })
        .ok()
        .map(|()| nonce)
}

/// Prints the invite, and copies it when someone is at the console (not in
/// scripts, which must not replace the user's clipboard).
fn share_invite(invite: &RoomInvite) {
    let text = invite.text();
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!("room invite: {text}");
        return;
    }
    match crate::clipboard::set_text(&text) {
        Ok(()) => println!("room invite (copied to the clipboard): {text}"),
        Err(error) => println!("room invite: {text} (not copied: {error})"),
    }
}

/// A viewer's open room connection, kept to say goodbye and to notice the
/// host leaving.
pub struct RoomLink {
    client: RoomClient,
    events: Option<Receiver<RoomEvent>>,
    identity: Arc<Identity>,
    host_key: PublicKey,
    stream: Stream,
}

/// Viewer: signs in to the room, sends our offer for `host_key`'s `stream`
/// (screen or camera) and waits for its signed answer.
pub fn watch(
    profile: &Profile,
    network: &NetworkConfig,
    args: &RoomArgs,
    host_key: PublicKey,
    stream: Stream,
) -> Result<(ViewerSession, RoomLink), Box<dyn Error>> {
    let (client, events) =
        RoomClient::start(args.config(&profile.name), Arc::clone(&profile.identity));
    let deadline = Instant::now() + WATCH_TIMEOUT;
    let welcome = loop {
        match next(&events, deadline)? {
            RoomEvent::Connected(welcome) => break welcome,
            RoomEvent::Ended { reason } => return Err(format!("room: {reason}").into()),
            RoomEvent::Disconnected { reason, .. } => println!("room: {reason}; retrying"),
            _ => {}
        }
    };
    let host_code = host_key.to_string().replace('-', "");
    match welcome.presence.iter().find(|p| p.key == host_code) {
        Some(p) if shares(p, stream) => {}
        Some(_) => println!("room: the host is online but not sharing that yet"),
        None => return Err("room: the host is not online in this room".into()),
    }
    let (mut session, offer) = ViewerSession::offer_network(network)?;
    let offer = Message::Offer {
        sdp: offer,
        profile: profile.name.clone(),
        stream,
    };
    let nonce = send_sealed(&client, &profile.identity, &host_key, offer, None)
        .ok_or("room: could not send the offer")?;
    let mut verifier = Verifier::new(*profile.identity.public_key(), Trust::Keys(vec![host_key]));
    loop {
        match next(&events, deadline)? {
            RoomEvent::Signal { from, envelope } if from == host_key => {
                let opened = open(&mut verifier, &from, &envelope)?;
                match opened.message {
                    Message::Answer { sdp, .. }
                        if opened.reply_to.as_deref() == Some(nonce.as_str()) =>
                    {
                        session.accept_answer(&sdp)?;
                        break;
                    }
                    Message::Bye {
                        reason,
                        stream: theirs,
                    } if theirs == stream => {
                        return Err(format!("host refused: {reason}").into());
                    }
                    _ => {}
                }
            }
            RoomEvent::SignalFailed { reason, .. } => {
                return Err(format!("room: offer not delivered ({reason})").into());
            }
            RoomEvent::Ended { reason } => return Err(format!("room: {reason}").into()),
            _ => {}
        }
    }
    Ok((
        session,
        RoomLink {
            client,
            events: Some(events),
            identity: Arc::clone(&profile.identity),
            host_key,
            stream,
        },
    ))
}

fn next(events: &Receiver<RoomEvent>, deadline: Instant) -> Result<RoomEvent, Box<dyn Error>> {
    events
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "room: no answer in time".into())
}

impl RoomLink {
    /// A thread that sets `gone` (and wakes the viewer) when the room says
    /// the host stopped sharing or went offline.
    pub fn watch_host(
        &mut self,
        gone: Arc<AtomicBool>,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        let events = self.events.take().expect("watched once");
        let (host_key, stream) = (self.host_key, self.stream);
        std::thread::Builder::new()
            .name("room-watch".into())
            .spawn(move || {
                let mut grace = StopGrace::default();
                loop {
                    let event = match events.recv_timeout(Duration::from_millis(500)) {
                        Ok(RoomEvent::Ended { .. }) | Err(RecvTimeoutError::Disconnected) => break,
                        Ok(event) => Some(event),
                        Err(RecvTimeoutError::Timeout) => None,
                    };
                    let now = Instant::now();
                    if let Some(event) = &event {
                        grace.observe(event, &host_key, stream, now);
                    }
                    if grace.expired(now) {
                        tracing::info!("the host stopped sharing");
                        gone.store(true, Ordering::Relaxed);
                        wake();
                        break;
                    }
                }
            })
    }

    /// Says goodbye to the host (unless it left) and leaves the room
    /// connection.
    pub fn finish(self, reason: &str, say_bye: bool) {
        if say_bye {
            let bye = Message::Bye {
                reason: reason.into(),
                stream: self.stream,
            };
            let _ = send_sealed(&self.client, &self.identity, &self.host_key, bye, None);
        }
        self.client.stop();
    }
}

/// How long a watched screen may be missing from the room before the view
/// ends. The room's connections blink (Cloudflare restarts its WebSocket
/// proxy and closes every socket at once; a reconnecting host is "online,
/// not sharing" until it shares again), while the video goes straight
/// between the PCs and does not blink with them. A host that stops on
/// purpose ends the view at once with a message on the video connection;
/// one that vanished ends it when the video connection drops.
pub const STOP_GRACE: Duration = Duration::from_secs(10);

/// Follows the room for one watched screen: when it went missing, and
/// whether it stayed missing for [`STOP_GRACE`]. Only the room's presence
/// counts: a goodbye from the host's key is no sign, because a host in a
/// room never sends one to its viewers, while the same person watching
/// *our* screen does when they stop (same key and stream).
#[derive(Debug, Default)]
pub struct StopGrace {
    missing_since: Option<Instant>,
}

impl StopGrace {
    pub fn observe(
        &mut self,
        event: &RoomEvent,
        host_key: &PublicKey,
        stream: Stream,
        now: Instant,
    ) {
        let host_code = host_key.to_string().replace('-', "");
        let sharing = match event {
            RoomEvent::Presence(p) if p.key == host_code => p.online && shares(p, stream),
            // Back in the room: what it says now.
            RoomEvent::Connected(welcome) => welcome
                .presence
                .iter()
                .any(|p| p.key == host_code && p.online && shares(p, stream)),
            _ => return,
        };
        if sharing {
            self.missing_since = None;
        } else {
            self.missing_since.get_or_insert(now);
        }
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.missing_since
            .is_some_and(|since| now.saturating_duration_since(since) >= STOP_GRACE)
    }
}

/// Whether `presence` shows `stream` live.
fn shares(presence: &rooms::Presence, stream: Stream) -> bool {
    match stream {
        Stream::Screen => presence.screen.is_some(),
        Stream::Camera => presence.camera.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(key: &PublicKey, online: bool, screen: bool) -> RoomEvent {
        let screen = screen.then(|| {
            serde_json::json!({
                "kind": "desktop", "name": "Monitor 1",
                "width": 1920, "height": 1080, "fps": 60, "started_at": 1
            })
        });
        let json = serde_json::json!({
            "key": key.to_string().replace('-', ""),
            "online": online,
            "entered": online,
            "screen": screen,
        });
        RoomEvent::Presence(serde_json::from_value(json).unwrap())
    }

    /// `events` one after another at `start`, then whether the view ends
    /// `after` later.
    fn ends(events: &[RoomEvent], host: &PublicKey, stream: Stream, after: Duration) -> bool {
        let start = Instant::now();
        let mut grace = StopGrace::default();
        for event in events {
            grace.observe(event, host, stream, start);
        }
        grace.expired(start + after)
    }

    fn welcome(presence: Vec<RoomEvent>) -> RoomEvent {
        let presence = presence
            .into_iter()
            .map(|e| match e {
                RoomEvent::Presence(p) => p,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        let json = serde_json::json!({
            "room": { "name": "Sala" },
            "you": { "key": "k", "name": "Eu", "role": "member", "joined_at": 1 },
            "members": [],
        });
        let mut welcome: rooms::protocol::Welcome = serde_json::from_value(json).unwrap();
        welcome.presence = presence;
        RoomEvent::Connected(welcome)
    }

    #[test]
    fn the_view_ends_only_after_the_screen_stays_missing() {
        let host = *Identity::generate().unwrap().public_key();
        let other = *Identity::generate().unwrap().public_key();
        let long = STOP_GRACE;
        let short = STOP_GRACE - Duration::from_secs(1);
        let screen = Stream::Screen;
        // Sharing: never.
        assert!(!ends(&[presence(&host, true, true)], &host, screen, long));
        // Stopped or offline: only after the grace.
        for gone in [presence(&host, true, false), presence(&host, false, false)] {
            assert!(!ends(std::slice::from_ref(&gone), &host, screen, short));
            assert!(ends(&[gone], &host, screen, long));
        }
        // The room blinks: offline, online without the screen, sharing again.
        let blink = [
            presence(&host, false, false),
            presence(&host, true, false),
            presence(&host, true, true),
        ];
        assert!(!ends(&blink, &host, screen, long));
        // Someone else's presence counts for nothing; the host's camera is
        // not shared here.
        assert!(!ends(
            &[presence(&other, false, false)],
            &host,
            screen,
            long
        ));
        assert!(ends(
            &[presence(&host, true, true)],
            &host,
            Stream::Camera,
            long
        ));
    }

    #[test]
    fn coming_back_to_the_room_reads_the_welcome() {
        let host = *Identity::generate().unwrap().public_key();
        let screen = Stream::Screen;
        // Back before the host: missing until the host shares again.
        assert!(ends(&[welcome(vec![])], &host, screen, STOP_GRACE));
        assert!(!ends(
            &[welcome(vec![]), presence(&host, true, true)],
            &host,
            screen,
            STOP_GRACE
        ));
        // Back after it: still sharing, nothing to wait for.
        assert!(!ends(
            &[
                presence(&host, false, false),
                welcome(vec![presence(&host, true, true)])
            ],
            &host,
            screen,
            STOP_GRACE
        ));
    }

    #[test]
    fn a_goodbye_from_the_host_key_does_not_end_the_view() {
        // The host watching our screen and stopping sends this goodbye.
        let host = Identity::generate().unwrap();
        let viewer = *Identity::generate().unwrap().public_key();
        let bye = Message::Bye {
            reason: "no direct connection".into(),
            stream: Stream::Screen,
        };
        let (envelope, _) = signed::seal(&host, &viewer, bye, None, signed::now()).unwrap();
        let event = RoomEvent::Signal {
            from: *host.public_key(),
            envelope: serde_json::to_string(&envelope).unwrap(),
        };
        assert!(!ends(
            &[event],
            host.public_key(),
            Stream::Screen,
            STOP_GRACE
        ));
    }
}
