//! A link as bytes: frames of the protocol in and out of one TLS stream.
//!
//! One task a link. It reads what arrives, cuts it into frames
//! (`embra_swarm::wire::Frames`) and hands each to the driver; it writes
//! what the driver hands it. It ends when the other end closes, when a
//! frame is over the bound, when nothing arrived for as long as a link may
//! be quiet, or when the driver closes it; whichever it is, the driver is
//! told once that the link is down.

use std::time::Duration;

use embra_swarm::lobby::LinkId;
use embra_swarm::proto::LinkFrame;
use embra_swarm::wire::{Frames, framed};
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

/// How many frames wait to be written at most. A link whose other end
/// does not read is closed when this is full: the driver never waits for
/// one.
pub const QUEUE: usize = 512;
/// How long one frame may take to be written.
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

/// Runs a link over `stream` until it ends. `quiet` is how long nothing
/// may arrive: a member's link carries a pulse every second, a
/// candidate's waits for operators.
pub async fn run<S>(mut stream: S, link: LinkId, quiet: Duration, mut cmds: mpsc::Receiver<LinkCmd>, events: mpsc::Sender<LinkEvent>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut frames = Frames::default();
    let mut buffer = vec![0u8; 64 << 10];
    'link: loop {
        tokio::select! {
            read = tokio::time::timeout(quiet, stream.read(&mut buffer)) => {
                let Ok(Ok(count)) = read else { break };
                if count == 0 {
                    break;
                }
                frames.push(&buffer[..count]);
                loop {
                    match frames.next_frame() {
                        Ok(Some(bytes)) => {
                            let Ok(frame) = LinkFrame::decode(bytes.as_slice()) else { break 'link };
                            if events.send(LinkEvent::Frame(link, frame)).await.is_err() {
                                break 'link;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break 'link,
                    }
                }
            }
            cmd = cmds.recv() => match cmd {
                Some(LinkCmd::Send(frame)) => {
                    let bytes = framed(&frame.encode_to_vec());
                    let written = tokio::time::timeout(WRITE_WITHIN, async {
                        stream.write_all(&bytes).await?;
                        stream.flush().await
                    });
                    if !matches!(written.await, Ok(Ok(()))) {
                        break;
                    }
                }
                Some(LinkCmd::Close) | None => break,
            },
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.shutdown()).await;
    let _ = events.send(LinkEvent::Down(link)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_swarm::proto::{Bye, link_frame};
    use embra_swarm::wire::LINK_FRAME_MAX;

    fn bye(reason: &str) -> LinkFrame {
        LinkFrame { frame: Some(link_frame::Frame::Bye(Bye { reason: reason.to_string() })) }
    }

    fn pair() -> (mpsc::Sender<LinkCmd>, mpsc::Receiver<LinkEvent>, mpsc::Sender<LinkCmd>, mpsc::Receiver<LinkEvent>) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (a_cmds, a_rx) = mpsc::channel(QUEUE);
        let (b_cmds, b_rx) = mpsc::channel(QUEUE);
        let (a_events, a_out) = mpsc::channel(64);
        let (b_events, b_out) = mpsc::channel(64);
        tokio::spawn(run(a, 1, Duration::from_secs(3600), a_rx, a_events));
        tokio::spawn(run(b, 2, Duration::from_secs(3600), b_rx, b_events));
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
            tokio::spawn(run(link, 7, Duration::from_secs(3600), rx, events));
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
        tokio::spawn(run(link, 9, Duration::from_secs(20), rx, events));
        tokio::time::sleep(Duration::from_secs(19)).await;
        assert!(out.try_recv().is_err(), "not yet");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(out.recv().await, Some(LinkEvent::Down(9)));
    }
}
