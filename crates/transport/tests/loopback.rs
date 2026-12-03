//! Host and viewer sessions on 127.0.0.1 in one thread, driven alternately.

mod common;

use std::time::{Duration, Instant};

use common::{FPS, access_unit, host, is_keyframe, localhost};
use transport::{HostEvent, HostSession, VIDEO_CLOCK_HZ, ViewerEvent, ViewerSession};

struct Pair {
    host: HostSession,
    viewer: ViewerSession,
}

fn connect(host: &mut HostSession) -> (ViewerSession, transport::PeerId) {
    let (mut viewer, offer) = ViewerSession::offer(localhost()).unwrap();
    let (peer, answer) = host.accept(&offer).unwrap();
    viewer.accept_answer(&answer).unwrap();
    (viewer, peer)
}

fn step(host: &mut HostSession, viewer: &mut ViewerSession) {
    host.poll(Instant::now() + Duration::from_millis(1))
        .unwrap();
    viewer
        .poll(Instant::now() + Duration::from_millis(1))
        .unwrap();
}

fn wait_connected(pair: &mut Pair) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut host_ok, mut viewer_ok) = (false, false);
    while !(host_ok && viewer_ok) {
        assert!(Instant::now() < deadline, "no connection");
        step(&mut pair.host, &mut pair.viewer);
        while let Some(e) = pair.host.next_event() {
            host_ok |= matches!(e, HostEvent::Connected(_));
        }
        while let Some(e) = pair.viewer.next_event() {
            viewer_ok |= matches!(e, ViewerEvent::Connected);
        }
    }
}

/// Sends `count` frames from `first` at 60 fps; returns the indices received intact.
fn stream(pair: &mut Pair, first: u64, count: u64) -> Vec<u64> {
    let period = Duration::from_nanos(1_000_000_000 / FPS);
    let mut next = Instant::now();
    let mut received = Vec::new();
    let end = first + count;
    let mut index = first;
    let finish = Instant::now() + period * count as u32 + Duration::from_millis(500);
    while Instant::now() < finish {
        if index < end && Instant::now() >= next {
            pair.host
                .send_frame(
                    &access_unit(index),
                    index * VIDEO_CLOCK_HZ / FPS,
                    is_keyframe(index),
                )
                .unwrap();
            index += 1;
            next += period;
        }
        step(&mut pair.host, &mut pair.viewer);
        while let Some(event) = pair.viewer.next_event() {
            if let ViewerEvent::Frame(frame) = event {
                let id = frame.rtp_time * FPS / VIDEO_CLOCK_HZ;
                if *frame.data == *access_unit(id) {
                    received.push(id);
                }
            }
        }
        while pair.host.next_event().is_some() {}
    }
    received
}

#[test]
fn frames_arrive_intact() {
    let mut host = host();
    let (viewer, _) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);
    let received = stream(&mut pair, 0, 120);
    assert!(
        received.len() >= 115,
        "only {} of 120 frames intact",
        received.len()
    );
}

#[test]
fn the_diagnosis_follows_the_connection() {
    let mut host = host();
    let (viewer, peer) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    // Before any datagram: nothing arrived, the other side's address known.
    let before = pair.viewer.diagnosis();
    assert_eq!(before.verdict(), "nothing arrived from the other PC");
    assert_eq!(before.remote.local_network, 1);
    wait_connected(&mut pair);
    stream(&mut pair, 0, 30);

    let viewer = pair.viewer.diagnosis();
    let host = pair
        .host
        .peer_stats()
        .into_iter()
        .find(|s| s.id == peer)
        .unwrap()
        .diagnosis;
    for (side, d) in [("viewer", viewer), ("host", host)] {
        assert_eq!(d.verdict(), "connected", "{side}: {d}");
        assert!(d.path_found, "{side}: {d}");
        assert_eq!(d.remote.local_network, 1, "{side}: {d}");
        assert!(d.sent.checks > 0 && d.received.checks > 0, "{side}: {d}");
        assert!(d.sent.answers > 0 && d.received.answers > 0, "{side}: {d}");
        assert!(d.sent.dtls > 0 && d.received.dtls > 0, "{side}: {d}");
    }
    assert!(
        host.sent.media >= 30 && viewer.received.media >= 30,
        "{host} / {viewer}"
    );
}

#[test]
fn small_messages_go_both_ways_on_both_lanes() {
    use transport::Lane;
    let mut host = host();
    let (viewer, peer) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(pair.viewer.has_lane(Lane::Live)
        && pair.viewer.has_lane(Lane::Reliable)
        && pair.host.has_lane(peer, Lane::Live)
        && pair.host.has_lane(peer, Lane::Reliable))
    {
        assert!(Instant::now() < deadline, "lanes did not open");
        step(&mut pair.host, &mut pair.viewer);
    }
    assert!(pair.viewer.send_message(Lane::Live, b"pointer"));
    assert!(
        pair.host
            .send_message(peer, Lane::Reliable, &[7; 16 * 1024])
    );
    let (mut at_host, mut at_viewer) = (None, None);
    while at_host.is_none() || at_viewer.is_none() {
        assert!(Instant::now() < deadline, "messages did not arrive");
        step(&mut pair.host, &mut pair.viewer);
        at_host = at_host.or(pair.host.next_message());
        at_viewer = at_viewer.or(pair.viewer.next_message());
    }
    assert_eq!(at_host, Some((peer, Lane::Live, b"pointer".to_vec())));
    assert_eq!(at_viewer, Some((Lane::Reliable, vec![7; 16 * 1024])));
    // Too large for a lane.
    assert!(
        !pair
            .viewer
            .send_message(Lane::Reliable, &vec![0; 65 * 1024])
    );
}

#[test]
fn keyframe_request_reaches_the_host() {
    let mut host = host();
    let (viewer, peer) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);
    stream(&mut pair, 0, 10);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !pair.viewer.request_keyframe() {
        assert!(Instant::now() < deadline, "keyframe request not possible");
        step(&mut pair.host, &mut pair.viewer);
    }
    let mut got = false;
    while !got {
        assert!(Instant::now() < deadline, "no keyframe request at the host");
        step(&mut pair.host, &mut pair.viewer);
        while let Some(e) = pair.host.next_event() {
            got |= e == HostEvent::KeyframeRequested(peer);
        }
    }
}

#[test]
fn a_viewer_can_leave_and_another_join() {
    let mut host = host();
    let (viewer, first) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);
    assert!(stream(&mut pair, 0, 30).len() >= 28);
    pair.viewer.close();
    pair.host.remove(first);
    assert_eq!(pair.host.connected(), 0);

    let (viewer, second) = connect(&mut pair.host);
    assert_ne!(first, second);
    pair.viewer = viewer;
    wait_connected(&mut pair);
    assert!(stream(&mut pair, 30, 60).len() >= 57);
}

#[test]
fn a_frame_ends_the_viewer_poll_right_away() {
    let mut host = host();
    let (viewer, _) = connect(&mut host);
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);
    // Drain whatever is pending, then send one frame and wait with a long deadline.
    stream(&mut pair, 0, 5);
    while pair.viewer.next_event().is_some() {}
    pair.host
        .send_frame(&access_unit(1), VIDEO_CLOCK_HZ / FPS, false)
        .unwrap();
    let started = Instant::now();
    let mut got = false;
    while !got && started.elapsed() < Duration::from_secs(1) {
        pair.host
            .poll(Instant::now() + Duration::from_millis(1))
            .unwrap();
        pair.viewer
            .poll(Instant::now() + Duration::from_secs(1))
            .unwrap();
        while let Some(event) = pair.viewer.next_event() {
            got |= matches!(event, ViewerEvent::Frame(_));
        }
    }
    assert!(got, "no frame");
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "frame held for {:?}",
        started.elapsed()
    );
}

#[test]
fn the_host_can_make_the_offer_instead() {
    // Manual invites: the host offers, the viewer answers.
    let mut host = host();
    let (peer, offer) = host.invite().unwrap();
    let (viewer, answer) =
        ViewerSession::answer_network(&transport::gather::NetworkConfig::loopback(), &offer)
            .unwrap();
    host.accept_answer(peer, &answer).unwrap();
    assert!(
        host.accept_answer(peer, &answer).is_err(),
        "answer applied once"
    );
    let mut pair = Pair { host, viewer };
    wait_connected(&mut pair);

    let received = stream(&mut pair, 0, 60);
    assert!(
        received.len() >= 57,
        "only {} of 60 frames intact",
        received.len()
    );

    // Audio flows too, and the viewer knows the video media to ask for keyframes.
    let deadline = Instant::now() + Duration::from_secs(2);
    let (mut audio, mut keyframe_asked, mut sent) = (0, false, 0_u64);
    while audio < 10 || !keyframe_asked {
        assert!(
            Instant::now() < deadline,
            "audio {audio}, keyframe {keyframe_asked}"
        );
        pair.host
            .send_audio(&[0xF8, 0xFF, 0xFE], sent * transport::AUDIO_CLOCK_HZ / 50)
            .unwrap();
        sent += 1;
        let _ = pair.viewer.request_keyframe();
        step(&mut pair.host, &mut pair.viewer);
        while let Some(e) = pair.viewer.next_event() {
            audio += usize::from(matches!(e, ViewerEvent::Audio(_)));
        }
        while let Some(e) = pair.host.next_event() {
            keyframe_asked |= e == HostEvent::KeyframeRequested(peer);
        }
    }
}

/// The lanes open on a lossy network too: the open handshake of the live
/// lane (never retransmitted) must still be delivered (RFC 8832 sends it
/// reliably). 20% of what the viewer receives is lost, over many seeds; a lane may
/// take a few retransmission timeouts (~3 s, doubling) but must open.
#[test]
fn lanes_open_despite_loss() {
    use transport::Lane;
    use transport::impair::ImpairmentConfig;
    let mut failed = Vec::new();
    for seed in 0..6 {
        let mut host = host();
        let (mut viewer, peer) = connect(&mut host);
        viewer.set_impairment(Some(ImpairmentConfig {
            loss: 0.2,
            seed,
            ..ImpairmentConfig::default()
        }));
        let mut pair = Pair { host, viewer };
        let deadline = Instant::now() + Duration::from_secs(30);
        let lanes = |pair: &Pair| {
            [
                pair.viewer.has_lane(Lane::Live),
                pair.viewer.has_lane(Lane::Reliable),
                pair.host.has_lane(peer, Lane::Live),
                pair.host.has_lane(peer, Lane::Reliable),
            ]
        };
        while lanes(&pair) != [true; 4] && Instant::now() < deadline {
            step(&mut pair.host, &mut pair.viewer);
            while pair.host.next_event().is_some() {}
            while pair.viewer.next_event().is_some() {}
        }
        let open = lanes(&pair);
        if open != [true; 4] {
            failed.push((seed, open));
        }
    }
    // [viewer live, viewer reliable, host live, host reliable]
    assert!(
        failed.is_empty(),
        "lanes not open (seed, lanes): {failed:?}"
    );
}
