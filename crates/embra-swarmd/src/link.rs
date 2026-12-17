//! A link as bytes: frames of the protocol in and out of one TLS stream.
//!
//! One task a link. It reads what arrives, cuts it into frames
//! (`embra_swarm::wire::Frames`) and hands each to the driver; it writes
//! what the driver hands it, and reads while it writes. It ends when the
//! other end closes, when a frame is over the bound, when one of the
//! link's times runs out ([`Rules`]), or when the driver closes it;
//! whichever it is, the driver is told once that the link is down.

use std::time::Duration;

use embra_swarm::lobby::LinkId;
use embra_swarm::proto::LinkFrame;
use embra_swarm::wire::{Frames, framed};
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How many frames wait to be written at most. A link whose other end
/// does not read is closed when this is full: the driver never waits for
/// one.
pub const QUEUE: usize = 512;
/// How long a frame that is being written may make no progress.
const WRITE_WITHIN: Duration = Duration::from_secs(30);

/// What the driver asks of a link.
#[derive(Debug)]
pub enum LinkCmd {
    Send(LinkFrame),
    /// Close it, once what was sent before is out.
    Close,
}

/// What a link tells the driver.
#[derive(Debug, PartialEq)]
pub enum LinkEvent {
    Frame(LinkId, LinkFrame),
    Down(LinkId),
}

/// A link's times. Each is counted from what it says and moved by nothing
/// else: a frame that is sent does not make a link less quiet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// How long nothing may arrive.
    pub quiet: Duration,
    /// How long the link lasts at most, whatever arrives on it.
    pub life: Option<Duration>,
    /// How long after its start its first frame of the protocol has
    /// arrived.
    pub first_within: Option<Duration>,
    /// After how long of sending nothing an empty frame is sent, which
    /// says that this end is there and nothing more.
    pub fills: Option<Duration>,
}

impl Rules {
    /// A link to a member of this machine's epoch: it carries a pulse a
    /// second while its end counts for the epoch, and an empty frame
    /// whenever it sent nothing for a quarter of `quiet` (a start that
    /// reads its own log back sends no pulse), so that it is quiet only
    /// when the other end or the way to it is gone. It lasts as long as
    /// the two are members.
    pub fn member(quiet: Duration) -> Self {
        Self { quiet, life: None, first_within: None, fills: Some(quiet / 4) }
    }

    /// A link to a machine that is no member: it waits for operators, and
    /// lasts `life` at most. The certificate such a caller shows is
    /// checked against nothing but itself, so one that calls says its
    /// first frame within `speaks_within`, and none stays for good by
    /// sending a few bytes now and then.
    pub fn candidate(life: Duration, speaks_within: Option<Duration>) -> Self {
        Self { quiet: life, life: Some(life), first_within: speaks_within, fills: None }
    }
}

/// Runs a link over `stream` until it ends.
pub async fn run<S>(stream: S, link: LinkId, rules: Rules, mut cmds: mpsc::Receiver<LinkCmd>, events: mpsc::Sender<LinkEvent>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut frames = Frames::default();
    let mut buffer = vec![0u8; 64 << 10];
    let started = Instant::now();
    // When something last arrived, and when a write last got on.
    let (mut arrived, mut wrote) = (started, started);
    let mut spoke = false;
    // The frame that is being written and how much of it is out, then
    // whether what was written is still to be flushed.
    let mut out: Option<(Vec<u8>, usize)> = None;
    let mut flushes = false;
    'link: loop {
        let writing = out.is_some() || flushes;
        let mut ends = arrived + rules.quiet;
        if let Some(life) = rules.life {
            ends = ends.min(started + life);
        }
        if let (false, Some(within)) = (spoke, rules.first_within) {
            ends = ends.min(started + within);
        }
        if writing {
            ends = ends.min(wrote + WRITE_WITHIN);
        }
        let fills = rules.fills.filter(|_| !writing).map(|every| wrote + every);
        tokio::select! {
            read = reader.read(&mut buffer) => {
                let Ok(count) = read else { break };
                if count == 0 {
                    break;
                }
                arrived = Instant::now();
                frames.push(&buffer[..count]);
                loop {
                    match frames.next_frame() {
                        // An empty frame is the wire's own: the other end is
                        // there. It is no frame of the protocol.
                        Ok(Some(bytes)) if bytes.is_empty() => {}
                        Ok(Some(bytes)) => {
                            let Ok(frame) = LinkFrame::decode(bytes.as_slice()) else { break 'link };
                            spoke = true;
                            if events.send(LinkEvent::Frame(link, frame)).await.is_err() {
                                break 'link;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break 'link,
                    }
                }
            }
            // The next frame is taken once the one before is out: a close
            // that follows it waits for it.
            cmd = cmds.recv(), if !writing => match cmd {
                Some(LinkCmd::Send(frame)) => {
                    out = Some((framed(&frame.encode_to_vec()), 0));
                    wrote = Instant::now();
                }
                Some(LinkCmd::Close) | None => break,
            },
            // Written beside the read, never before it: two ends that each
            // write more than the way between them holds would otherwise
            // both wait for the other to read.
            done = async {
                match &out {
                    Some((bytes, at)) => writer.write(&bytes[*at..]).await.map(Some),
                    None => writer.flush().await.map(|()| None),
                }
            }, if writing => match done {
                Ok(Some(0)) | Err(_) => break,
                Ok(Some(count)) => {
                    wrote = Instant::now();
                    if let Some((bytes, at)) = &mut out {
                        *at += count;
                        if *at >= bytes.len() {
                            out = None;
                            flushes = true;
                        }
                    }
                }
                Ok(None) => {
                    wrote = Instant::now();
                    flushes = false;
                }
            },
            () = tokio::time::sleep_until(ends) => break,
            () = async {
                match fills {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                out = Some((framed(&[]), 0));
                wrote = Instant::now();
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), writer.shutdown()).await;
    let _ = events.send(LinkEvent::Down(link)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_swarm::proto::{Bye, link_frame};
    use embra_swarm::wire::LINK_FRAME_MAX;

    /// A link with no time but a long quiet one: what a test of the frames
    /// alone runs on.
    const QUIET_FOR_AN_HOUR: Rules = Rules { quiet: Duration::from_secs(3600), life: None, first_within: None, fills: None };

    fn bye(reason: &str) -> LinkFrame {
        LinkFrame { frame: Some(link_frame::Frame::Bye(Bye { reason: reason.to_string() })) }
    }

    fn pair() -> (mpsc::Sender<LinkCmd>, mpsc::Receiver<LinkEvent>, mpsc::Sender<LinkCmd>, mpsc::Receiver<LinkEvent>) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (a_cmds, a_rx) = mpsc::channel(QUEUE);
        let (b_cmds, b_rx) = mpsc::channel(QUEUE);
        let (a_events, a_out) = mpsc::channel(64);
        let (b_events, b_out) = mpsc::channel(64);
        tokio::spawn(run(a, 1, QUIET_FOR_AN_HOUR, a_rx, a_events));
        tokio::spawn(run(b, 2, QUIET_FOR_AN_HOUR, b_rx, b_events));
        (a_cmds, a_out, b_cmds, b_out)
    }

    /// Frames arrive whole and in the order they were sent, small and
    /// large; a link that is closed is down at both ends, once each.
    #[tokio::test]
    async fn frames_arrive_whole_and_in_order_and_a_closed_link_is_down_at_both_ends() {
        let (a, mut a_out, _b, mut b_out) = pair();
        let large = "x".repeat(300_000);
        for reason in ["first", large.as_str(), "third"] {
            a.send(LinkCmd::Send(bye(reason))).await.unwrap();
        }
        for reason in ["first", large.as_str(), "third"] {
            assert_eq!(b_out.recv().await, Some(LinkEvent::Frame(2, bye(reason))));
        }
        a.send(LinkCmd::Send(bye("last"))).await.unwrap();
        a.send(LinkCmd::Close).await.unwrap();
        assert_eq!(b_out.recv().await, Some(LinkEvent::Frame(2, bye("last"))), "what was sent before the close is out");
        assert_eq!(b_out.recv().await, Some(LinkEvent::Down(2)));
        assert_eq!(a_out.recv().await, Some(LinkEvent::Down(1)));
        assert_eq!(a_out.recv().await, None, "told once");
    }

    /// A frame whose length is over the bound ends the link before a byte
    /// of it is kept, and so do bytes that are no frame of the protocol.
    #[tokio::test]
    async fn a_frame_over_the_bound_ends_the_link() {
        for bytes in [((LINK_FRAME_MAX + 1) as u32).to_be_bytes().to_vec(), [&[0, 0, 0, 3][..], &[0xff, 0xff, 0xff][..]].concat()] {
            let (mut raw, link) = tokio::io::duplex(1 << 16);
            let (_cmds, rx) = mpsc::channel(QUEUE);
            let (events, mut out) = mpsc::channel(8);
            tokio::spawn(run(link, 7, QUIET_FOR_AN_HOUR, rx, events));
            raw.write_all(&bytes).await.unwrap();
            assert_eq!(out.recv().await, Some(LinkEvent::Down(7)));
        }
    }

    /// A link on which nothing arrives for as long as it may be quiet is
    /// down: a machine that went without a word is not waited for.
    #[tokio::test(start_paused = true)]
    async fn a_link_that_is_quiet_too_long_is_down() {
        let (_raw, link) = tokio::io::duplex(1 << 16);
        let (_cmds, rx) = mpsc::channel(QUEUE);
        let (events, mut out) = mpsc::channel(8);
        tokio::spawn(run(link, 9, Rules { quiet: Duration::from_secs(20), ..QUIET_FOR_AN_HOUR }, rx, events));
        tokio::time::sleep(Duration::from_secs(19)).await;
        assert!(out.try_recv().is_err(), "not yet");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(out.recv().await, Some(LinkEvent::Down(9)));
    }

    /// A link's quiet time is counted from what last arrived, and a frame
    /// that is sent does not move it. A member's link is sent a pulse a
    /// second: with the time counted anew at every pass of the loop, the
    /// link to a machine that had lost its power was never quiet, stood
    /// until the kernel gave it up, and the one-link rule refused the
    /// machine's new call meanwhile (the second look at the swarm,
    /// 2026-12-17).
    #[tokio::test(start_paused = true)]
    async fn a_link_on_which_nothing_arrives_is_down_though_frames_are_sent_on_it() {
        let (_raw, link) = tokio::io::duplex(1 << 16);
        let (cmds, rx) = mpsc::channel(QUEUE);
        let (events, mut out) = mpsc::channel(8);
        tokio::spawn(run(link, 9, Rules { quiet: Duration::from_secs(20), ..QUIET_FOR_AN_HOUR }, rx, events));
        for _ in 0..19 {
            cmds.send(LinkCmd::Send(bye("a pulse"))).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(out.try_recv().is_err(), "not yet");
        cmds.send(LinkCmd::Send(bye("a pulse"))).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(out.try_recv(), Ok(LinkEvent::Down(9)), "twenty seconds after its start, whatever was sent");
    }

    /// A link to a machine that is no member lasts as long as its life and
    /// no longer, whatever arrives on it: a caller nobody knows held its
    /// link for good by sending a few bytes every five minutes.
    #[tokio::test(start_paused = true)]
    async fn a_link_to_a_machine_that_is_no_member_ends_at_its_time_whatever_arrives() {
        let (mut raw, link) = tokio::io::duplex(1 << 16);
        let (_cmds, rx) = mpsc::channel(QUEUE);
        let (events, mut out) = mpsc::channel(64);
        tokio::spawn(run(link, 4, Rules::candidate(Duration::from_secs(360), None), rx, events));
        for _ in 0..35 {
            raw.write_all(&framed(&bye("still here").encode_to_vec())).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        let mut heard = Vec::new();
        while let Ok(event) = out.try_recv() {
            heard.push(event);
        }
        assert_eq!(heard.len(), 35, "every frame was handed on, and the link is up at 350 seconds");
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(out.try_recv(), Ok(LinkEvent::Down(4)));
    }

    /// A machine that calls and says no frame of the protocol is not kept:
    /// its link ends when the time for its first frame is over, and an
    /// empty frame is none. One that speaks in time stays.
    #[tokio::test(start_paused = true)]
    async fn a_caller_that_says_no_frame_of_the_protocol_is_closed() {
        let rules = Rules::candidate(Duration::from_secs(360), Some(Duration::from_secs(10)));
        let (mut raw, link) = tokio::io::duplex(1 << 16);
        let (_cmds, rx) = mpsc::channel(QUEUE);
        let (events, mut out) = mpsc::channel(8);
        tokio::spawn(run(link, 5, rules, rx, events));
        for _ in 0..9 {
            raw.write_all(&framed(&[])).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(out.try_recv().is_err(), "not yet, and an empty frame is handed to nobody");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(out.try_recv(), Ok(LinkEvent::Down(5)));

        let (mut raw, link) = tokio::io::duplex(1 << 16);
        let (_cmds, rx) = mpsc::channel(QUEUE);
        let (events, mut out) = mpsc::channel(8);
        tokio::spawn(run(link, 6, rules, rx, events));
        tokio::time::sleep(Duration::from_secs(9)).await;
        raw.write_all(&framed(&bye("hello").encode_to_vec())).await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(out.try_recv(), Ok(LinkEvent::Frame(6, bye("hello"))));
        assert!(out.try_recv().is_err(), "it spoke in time: the link is up");
    }

    /// A member's link stays up while both ends are there and neither has
    /// anything to say: each sends an empty frame when it sent nothing for
    /// a quarter of the quiet time, and none of them reaches the driver.
    #[tokio::test(start_paused = true)]
    async fn a_members_link_stays_up_while_both_ends_are_there_and_say_nothing() {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (_a_cmds, a_rx) = mpsc::channel(QUEUE);
        let (_b_cmds, b_rx) = mpsc::channel(QUEUE);
        let (a_events, mut a_out) = mpsc::channel(8);
        let (b_events, mut b_out) = mpsc::channel(8);
        tokio::spawn(run(a, 1, Rules::member(Duration::from_secs(20)), a_rx, a_events));
        tokio::spawn(run(b, 2, Rules::member(Duration::from_secs(20)), b_rx, b_events));
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert!(a_out.try_recv().is_err() && b_out.try_recv().is_err(), "neither is down, and neither was handed a frame");
        // One end goes without a word: the other is down a quiet time later.
        drop(_a_cmds);
        assert_eq!(a_out.recv().await, Some(LinkEvent::Down(1)));
        assert_eq!(b_out.recv().await, Some(LinkEvent::Down(2)));
    }

    /// Two ends that each write more than the way between them holds both
    /// get their frame through: a link reads while it writes. Written
    /// before the read, each waited for the other to read until the
    /// write's time was over, and both dropped the link.
    #[tokio::test(start_paused = true)]
    async fn two_ends_that_each_write_more_than_the_way_holds_both_get_through() {
        let (a, b) = tokio::io::duplex(4 << 10);
        let (a_cmds, a_rx) = mpsc::channel(QUEUE);
        let (b_cmds, b_rx) = mpsc::channel(QUEUE);
        let (a_events, mut a_out) = mpsc::channel(8);
        let (b_events, mut b_out) = mpsc::channel(8);
        tokio::spawn(run(a, 1, QUIET_FOR_AN_HOUR, a_rx, a_events));
        tokio::spawn(run(b, 2, QUIET_FOR_AN_HOUR, b_rx, b_events));
        let (from_a, from_b) = ("a".repeat(600_000), "b".repeat(600_000));
        a_cmds.send(LinkCmd::Send(bye(&from_a))).await.unwrap();
        b_cmds.send(LinkCmd::Send(bye(&from_b))).await.unwrap();
        assert_eq!(b_out.recv().await, Some(LinkEvent::Frame(2, bye(&from_a))));
        assert_eq!(a_out.recv().await, Some(LinkEvent::Frame(1, bye(&from_b))));
    }
}
