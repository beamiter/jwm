//! A browser with an explicit LAN grant can upgrade an active HTTPS video
//! session. ICE Lite replies only to datagrams received on the selected LAN.
//! No STUN server, TURN, advertised remote candidates or public listener.
use super::{
    http::MAX_BODY,
    media::{Subscription, Video, segments},
    session::{FeedbackRegistry, Reply, StreamOptions},
    transport::Action,
};
use jwm::remote::{RemoteResult, lan::Network};
use serde::Deserialize;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use str0m::{
    Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig,
    change::SdpOffer,
    net::{Protocol, Receive},
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(4);
const BLOCK: usize = 12 * 1024;
const MAX_BUFFER: usize = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    sdp: String,
}

impl Offer {
    fn parse(body: &[u8]) -> RemoteResult<SdpOffer> {
        let Self { sdp } = serde_json::from_slice(body)?;
        let mut media = sdp.lines().filter(|l| l.trim().starts_with("m="));
        if !media.next().is_some_and(|l| {
            l.starts_with("m=application ") && l.ends_with(" UDP/DTLS/SCTP webrtc-datachannel")
        }) || media.next().is_some()
            || sdp
                .lines()
                .any(|l| l.trim().starts_with("a=candidate:") || l.trim() == "a=ice-lite")
        {
            return Err("Expected one browser data channel without ICE candidates".into());
        }
        Ok(SdpOffer::from_sdp_string(&sdp)?)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VideoControl {
    pub(super) paused: bool,
    #[serde(default)]
    pub(super) monitor: Option<usize>,
    #[serde(default)]
    pub(super) rtt_ms: Option<u32>,
    #[serde(default)]
    pub(super) save_data: bool,
}

pub(super) enum Operation {
    Start(StreamOptions),
    Video(VideoControl),
    Input(Vec<u8>),
    Feedback(Vec<u8>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: u32,
    op: String,
    #[serde(default)]
    data: serde_json::Value,
}

impl Message {
    fn parse(bytes: &[u8], last: u32) -> RemoteResult<(u32, Operation)> {
        if bytes.len() > MAX_BODY + 96 {
            return Err("Oversize control message".into());
        }
        let Self { id, op, data } = serde_json::from_slice(bytes)?;
        if last.checked_add(1) != Some(id) {
            return Err("Out-of-order control message".into());
        }
        let data = serde_json::to_vec(&data)?;
        if data.len() > MAX_BODY {
            return Err("Oversize control payload".into());
        }
        Ok((
            id,
            match (last, op.as_str()) {
                (0, "start") if data == b"null" => Operation::Start(StreamOptions::default()),
                (0, "start") => Operation::Start(serde_json::from_slice(&data)?),
                (1.., "video") => Operation::Video(serde_json::from_slice(&data)?),
                (1.., "input") => Operation::Input(data),
                (1.., "feedback") => Operation::Feedback(data),
                _ => return Err("Unsupported control message".into()),
            },
        ))
    }
}

pub(super) struct Path {
    socket: UdpSocket,
    network: Network,
    rtc: Rtc,
}

impl Path {
    pub(super) fn answer(ip: Ipv4Addr, body: &[u8]) -> RemoteResult<(Self, Vec<u8>)> {
        let offer = Offer::parse(body)?;
        let network = Network::for_source(ip)?;
        let socket = UdpSocket::bind((ip, 0))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        let mut rtc = RtcConfig::new()
            .set_ice_lite(true)
            .set_sctp_max_buffered_amount(MAX_BUFFER)
            .set_sctp_max_message_size(16 * 1024)
            .build(Instant::now());
        let candidate = Candidate::host(socket.local_addr()?, "udp")?;
        rtc.add_local_candidate(candidate)
            .ok_or("LAN address not accepted")?;
        let answer = rtc.sdp_api().accept_offer(offer)?;
        Ok((
            Self {
                socket,
                network,
                rtc,
            },
            serde_json::to_vec(&answer)?,
        ))
    }

    pub(super) fn run(
        mut self,
        sub: Arc<Subscription>,
        feedback: Option<&FeedbackRegistry>,
        stop: &AtomicBool,
        mut dispatch: impl FnMut(Action) -> RemoteResult<Reply>,
    ) -> RemoteResult<()> {
        let addr = self.socket.local_addr()?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let mut channel = None;
        let mut last = 0;
        let mut video = Video::new(sub.clone());
        let mut bytes = [0; 4096];
        let mut check_network = Instant::now() + Duration::from_secs(2);
        while self.rtc.is_alive() && !stop.load(Ordering::Acquire) && !sub.is_revoked() {
            let now = Instant::now();
            if last == 0 && now >= deadline {
                break;
            }
            if now >= check_network {
                let current = Network::for_source(self.network.source)?;
                if current.mask != self.network.mask {
                    break;
                }
                check_network = now + Duration::from_secs(2);
            }
            let timeout = match self.rtc.poll_output()? {
                Output::Transmit(packet) => {
                    if !self.network.allows(packet.destination) {
                        break;
                    }
                    self.socket.send_to(&packet.contents, packet.destination)?;
                    continue;
                }
                Output::Event(event) => {
                    match event {
                        Event::ChannelOpen(id, label) => {
                            if channel.is_some() || label != "jwm-remote-v1" {
                                break;
                            }
                            channel = Some(id);
                        }
                        Event::ChannelClose(_)
                        | Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                            break;
                        }
                        Event::ChannelData(message) => {
                            if message.binary || Some(message.id) != channel {
                                break;
                            }
                            let (id, op) = Message::parse(&message.data, last)?;
                            let resume_now = matches!(
                                &op,
                                Operation::Start(_)
                                    | Operation::Video(VideoControl { paused: false, .. })
                            );
                            let code = match op {
                                Operation::Feedback(ref data) => {
                                    if let Some(code) =
                                        feedback.and_then(|reg| reg.handle_direct(&sub, data))
                                    {
                                        code
                                    } else {
                                        let Reply::Status(code) =
                                            dispatch(Action::Channel(sub.clone(), op))?
                                        else {
                                            break;
                                        };
                                        code
                                    }
                                }
                                op => {
                                    let Reply::Status(code) =
                                        dispatch(Action::Channel(sub.clone(), op))?
                                    else {
                                        break;
                                    };
                                    code
                                }
                            };
                            if last == 0 && code != 204 {
                                break;
                            }
                            if resume_now && code == 204 {
                                video.next = Instant::now();
                            }
                            let reply =
                                serde_json::to_vec(&serde_json::json!({"id": id, "code": code}))?;
                            let Some(mut out) = self.rtc.channel(message.id) else {
                                break;
                            };
                            if !out.write(false, &reply)? {
                                break;
                            }
                            last = id;
                        }
                        _ => {}
                    }
                    continue;
                }
                Output::Timeout(timeout) => timeout,
            };
            let now = Instant::now();
            let next = if last != 0 {
                if video.finished {
                    break;
                }
                if sub.is_paused() {
                    now + Duration::from_millis(100)
                } else {
                    if let Some(record) = video
                        .poll(|sub, revision| dispatch(Action::Capture(sub.clone(), revision)))?
                    {
                        let Some(mut out) = self.rtc.channel(channel.ok_or("Missing channel")?)
                        else {
                            break;
                        };
                        // A partial coded picture cannot be silently discarded.
                        // On backpressure discard this path and start a fresh IDR via HTTPS.
                        for block in segments(&record).flat_map(|part| part.chunks(BLOCK)) {
                            if !out.write(true, block)? {
                                return Err("Direct video is backlogged".into());
                            }
                        }
                        continue;
                    }
                    video.next
                }
            } else {
                deadline.min(now + Duration::from_millis(100))
            };
            let wait = timeout.min(next).saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                self.socket.set_read_timeout(Some(wait))?;
                match self.socket.recv_from(&mut bytes) {
                    Ok((n, source)) => {
                        if !self.network.allows(source) {
                            continue;
                        }
                        let Ok(contents) = bytes[..n].try_into() else {
                            continue;
                        };
                        let rx = Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: addr,
                            contents,
                        };
                        self.rtc.handle_input(Input::Receive(Instant::now(), rx))?;
                        continue;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            self.rtc.handle_input(Input::Timeout(Instant::now()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ordered_control_after_explicit_start() {
        assert!(Message::parse(br#"{"id":1,"op":"start"}"#, 0).is_ok());
        let input = br#"{"id":2,"op":"input","data":{"type":"release"}}"#;
        assert!(Message::parse(input, 1).is_ok());
        assert!(Message::parse(input, 0).is_err());
        assert!(Message::parse(input, 2).is_err());
        assert!(Message::parse(br#"{"id":2,"op":"files"}"#, 1).is_err());
        assert!(Message::parse(br#"{"id":2,"op":"input","token":"x"}"#, 1).is_err());
    }

    #[test]
    fn start_and_video_control_accept_bounded_options_and_reject_unknown_fields() {
        let (id, op) = Message::parse(
            br#"{"id":1,"op":"start","data":{"monitor":1,"rtt_ms":180,"save_data":true}}"#,
            0,
        )
        .unwrap();
        assert_eq!(id, 1);
        let Operation::Start(opts) = op else {
            panic!("expected Start");
        };
        assert_eq!(
            (opts.monitor, opts.rtt_ms, opts.save_data),
            (Some(1), Some(180), true)
        );

        assert!(
            Message::parse(
                br#"{"id":1,"op":"start","data":{"monitor":0,"extra":1}}"#,
                0
            )
            .is_err()
        );

        // `video` pause/resume requires an already started channel.
        assert!(Message::parse(br#"{"id":1,"op":"video","data":{"paused":true}}"#, 0).is_err());

        let (_, op) =
            Message::parse(br#"{"id":2,"op":"video","data":{"paused":true}}"#, 1).unwrap();
        assert!(matches!(
            op,
            Operation::Video(VideoControl {
                paused: true,
                monitor: None,
                ..
            })
        ));

        let (_, op) = Message::parse(
            br#"{"id":3,"op":"video","data":{"paused":false,"monitor":0,"rtt_ms":90}}"#,
            2,
        )
        .unwrap();
        assert!(matches!(
            op,
            Operation::Video(VideoControl {
                paused: false,
                monitor: Some(0),
                rtt_ms: Some(90),
                save_data: false,
            })
        ));

        assert!(
            Message::parse(
                br#"{"id":4,"op":"video","data":{"paused":false,"unknown":true}}"#,
                3
            )
            .is_err()
        );
    }
}
