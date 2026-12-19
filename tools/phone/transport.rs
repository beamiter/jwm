//! Fixed concurrency for TLS and static assets. Only the owner thread can
//! authorize a request or access the display.
use super::{
    http::{self, Request},
    session::{Reply, Session},
};
use jwm::remote::RemoteResult;
use nix::poll::{PollFd, PollFlags, poll};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

struct Exchange {
    request: Request,
    reply: mpsc::Sender<Reply>,
}

pub(super) fn serve(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    authority: &str,
    mut session: Session,
) -> RemoteResult<()> {
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        flag::register(signal, stop.clone())?;
    }
    std::thread::scope(|scope| {
        // Workers wait for their own replies, bounding the queue as well
        // as the number of simultaneous connections and in-flight frames.
        let (send, receive) = mpsc::channel();
        for _ in 0..6 {
            let (socket, config, send, stop) = (&listener, &config, send.clone(), &stop);
            scope.spawn(move || {
                let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
                while !stop.load(Ordering::Relaxed) {
                    match poll(&mut fds, 200u16) {
                        Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    match socket.accept() {
                        Ok((stream, peer)) => {
                            if peer.ip().is_loopback()
                                || matches!(peer.ip(), std::net::IpAddr::V4(ip) if ip.is_private())
                            {
                                // Client errors have no effect on other clients. In particular,
                                // never log incoming bytes, bearer tokens, or pairing attempts.
                                let _ = exchange(stream, config.clone(), authority, &send);
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionAborted
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        drop(send);
        let result = dispatch(&receive, &mut session, &stop);
        stop.store(true, Ordering::Relaxed);
        drop(receive);
        drop(session); // release any held buttons before waiting for TLS shutdown
        result
    })
}

fn dispatch(
    receive: &mpsc::Receiver<Exchange>,
    session: &mut Session,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    while !stop.load(Ordering::Relaxed) && session.active()? {
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(Exchange { request, reply }) => {
                if stop.load(Ordering::Relaxed) || !session.active()? {
                    break;
                }
                let response = session.handle(request)?;
                let _ = reply.send(response);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("phone listener stopped".into());
            }
        }
    }
    eprintln!("Phone sharing ended.");
    Ok(())
}

// A per-read timeout alone would allow a partial request to occupy a worker
// indefinitely. Bound the complete handshake and request, then the response.
struct Socket(TcpStream, Instant);

impl Socket {
    fn remaining(&self) -> io::Result<Duration> {
        self.1
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(self.remaining()?))?;
        self.0.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(self.remaining()?))?;
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn exchange(
    socket: TcpStream,
    config: Arc<ServerConfig>,
    authority: &str,
    send: &mpsc::Sender<Exchange>,
) -> RemoteResult<()> {
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    let mut stream = StreamOwned::new(
        ServerConnection::new(config)?,
        Socket(socket, Instant::now() + Duration::from_secs(4)),
    );
    let request = http::read_request(&mut stream, authority);
    stream.sock.1 = Instant::now() + Duration::from_secs(4);
    match request {
        Err(status) => http::respond(&mut stream, status, "text/plain", &[])?,
        Ok(request) if request.method == "GET" => {
            let (mime, asset): (&str, &[u8]) = match request.path.as_str() {
                "/" => ("text/html; charset=utf-8", include_bytes!("index.html")),
                "/phone.css" => ("text/css; charset=utf-8", include_bytes!("phone.css")),
                "/phone.js" => ("text/javascript; charset=utf-8", include_bytes!("phone.js")),
                _ => return Err("unrecognized phone asset".into()),
            };
            http::respond(&mut stream, 200, mime, asset)?;
        }
        Ok(request) => {
            let (reply, received) = mpsc::channel();
            send.send(Exchange { request, reply })
                .map_err(|_| "phone sharing ended")?;
            match received.recv()? {
                Reply::Status(status) => http::respond(&mut stream, status, "text/plain", &[])?,
                Reply::Json(data) => http::respond(&mut stream, 200, "application/json", &data)?,
                Reply::Jpeg(data) => http::respond(&mut stream, 200, "image/jpeg", &data)?,
            }
        }
    }
    stream.conn.send_close_notify();
    stream.flush()?;
    Ok(())
}
