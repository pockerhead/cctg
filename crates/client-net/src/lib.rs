//! Native transport for the frontend link: newline JSON over TCP with the
//! shared TLS pin, and the join exchange on the hook listener.

#![forbid(unsafe_code)]

use std::{
    io,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use cctg_client_core::{Down, Endpoint, JoinError, LinkEvent, Transport, host_of, proto::MAX_DOWN};
use cctg_pin::{CertPin, pinned_config};
use rustls::pki_types::ServerName;
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tokio_rustls::TlsConnector;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_JOIN_ANSWER: u64 = 4096;

type Generation = Arc<Mutex<u64>>;
type Sink = Box<dyn Fn(LinkEvent) + Send>;

pub struct NetTransport {
    commands: mpsc::UnboundedSender<Command>,
    generation: Generation,
}

#[derive(Clone)]
struct Address {
    addr: String,
    pin: Option<String>,
}

impl Address {
    fn new(addr: &str, pin: Option<&str>) -> Self {
        Self {
            addr: addr.to_owned(),
            pin: pin.map(str::to_owned),
        }
    }
}

enum Open {
    Link(Address),
    Redeem {
        address: Address,
        code: String,
        name: String,
    },
    Unsupported,
}

enum Command {
    Open(u64, Open),
    Send(Vec<u8>),
    Close,
}

impl NetTransport {
    /// The callback runs on the link thread and should post the event to the
    /// caller, not wait for processing or call back into this transport.
    pub fn new(on_event: impl Fn(LinkEvent) + Send + 'static) -> io::Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, incoming) = mpsc::unbounded_channel();
        let generation = Generation::default();
        let worker_generation = Arc::clone(&generation);
        thread::Builder::new()
            .name("cctg-link".into())
            .spawn(move || {
                rt.block_on(worker(incoming, worker_generation, Box::new(on_event)));
            })?;
        Ok(Self {
            commands,
            generation,
        })
    }

    fn advance(&self) -> u64 {
        let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        *generation = generation.wrapping_add(1);
        *generation
    }

    fn start(&self, request: Open) {
        let _ = self.commands.send(Command::Open(self.advance(), request));
    }
}

impl Drop for NetTransport {
    fn drop(&mut self) {
        self.close();
    }
}

impl Transport for NetTransport {
    fn open(&mut self, to: Endpoint<'_>) {
        self.start(match to {
            Endpoint::Tcp { agent, pin } => Open::Link(Address::new(agent, pin)),
            Endpoint::Ws { .. } => Open::Unsupported,
        });
    }

    fn send(&mut self, frame: Vec<u8>) {
        let _ = self.commands.send(Command::Send(frame));
    }

    fn close(&mut self) {
        self.advance();
        let _ = self.commands.send(Command::Close);
    }

    fn redeem(&mut self, hook: &str, pin: Option<&str>, code: &str, name: &str) {
        self.start(Open::Redeem {
            address: Address::new(hook, pin),
            code: code.into(),
            name: name.into(),
        });
    }
}

async fn worker(
    mut commands: mpsc::UnboundedReceiver<Command>,
    generation: Generation,
    on_event: Sink,
) {
    let mut running: Option<JoinHandle<()>> = None;
    let mut output: Option<mpsc::UnboundedSender<Vec<u8>>> = None;
    // Tokio's current-thread runtime does not require the callback to be Sync.
    let on_event = Rc::new(on_event);
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            while let Some(command) = commands.recv().await {
                match command {
                    Command::Open(id, request) => {
                        if let Some(task) = running.take() {
                            task.abort();
                        }
                        let (tx, rx) = mpsc::unbounded_channel();
                        output = Some(tx);
                        let generation = Arc::clone(&generation);
                        running = Some(tokio::task::spawn_local(run(
                            id,
                            request,
                            rx,
                            generation,
                            Rc::clone(&on_event),
                        )));
                    }
                    Command::Send(frame) => {
                        if let Some(tx) = &output {
                            let _ = tx.send(frame);
                        }
                    }
                    Command::Close => {
                        if let Some(task) = running.take() {
                            task.abort();
                        }
                        output = None;
                    }
                }
            }
            if let Some(task) = running {
                task.abort();
            }
        })
        .await;
}

async fn run(
    id: u64,
    request: Open,
    out: mpsc::UnboundedReceiver<Vec<u8>>,
    generation: Generation,
    sink: Rc<Sink>,
) {
    let emit = |event| {
        // Hold the gate through callback delivery: once close returns no
        // callback from the old generation can begin.
        let active = generation.lock().unwrap_or_else(|e| e.into_inner());
        if *active == id {
            sink(event);
        }
    };
    match request {
        Open::Link(address) => {
            let result = match timeout(DIAL_TIMEOUT, connect(address)).await {
                Ok(Ok(stream)) => {
                    emit(LinkEvent::Up);
                    relay(stream, out, &emit).await
                }
                Ok(Err(why)) => why,
                Err(_) => Down::Timeout,
            };
            emit(LinkEvent::Down { why: result });
        }
        Open::Redeem {
            address,
            code,
            name,
        } => {
            let result = timeout(DIAL_TIMEOUT, redeem(address, &code, &name))
                .await
                .unwrap_or(Err(JoinError::Timeout));
            emit(LinkEvent::Redeemed(result));
        }
        Open::Unsupported => emit(LinkEvent::Down { why: Down::Io }),
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

async fn connect(address: Address) -> Result<Box<dyn Stream>, Down> {
    let tls = match address.pin {
        Some(value) => {
            let pin = CertPin::parse(&value).ok_or(Down::PinMismatch)?;
            let host = host_of(&address.addr).ok_or(Down::Io)?;
            let server = ServerName::try_from(host.to_owned()).map_err(|_| Down::Io)?;
            Some((
                TlsConnector::from(pinned_config(pin).map_err(|_| Down::Io)?),
                server,
            ))
        }
        None => None,
    };
    let tcp = TcpStream::connect(&address.addr).await.map_err(map_io)?;
    let _ = tcp.set_nodelay(true);
    let _ = SockRef::from(&tcp).set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(30))
            .with_interval(Duration::from_secs(10)),
    );
    match tls {
        None if !tcp
            .peer_addr()
            .map_err(map_io)?
            .ip()
            .to_canonical()
            .is_loopback() =>
        {
            Err(Down::PlainRefused)
        }
        None => Ok(Box::new(tcp)),
        Some((connector, server)) => connector
            .connect(server, tcp)
            .await
            .map(|tls| Box::new(tls) as Box<dyn Stream>)
            .map_err(|err| {
                if matches!(
                    err.get_ref()
                        .and_then(|e| e.downcast_ref::<rustls::Error>()),
                    Some(rustls::Error::InvalidCertificate(_))
                ) {
                    Down::PinMismatch
                } else {
                    map_io(err)
                }
            }),
    }
}

fn map_io(err: io::Error) -> Down {
    match err.kind() {
        io::ErrorKind::ConnectionRefused => Down::Refused,
        io::ErrorKind::TimedOut => Down::Timeout,
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => Down::Closed,
        _ => Down::Io,
    }
}

async fn relay(
    stream: Box<dyn Stream>,
    mut out: mpsc::UnboundedReceiver<Vec<u8>>,
    emit: &impl Fn(LinkEvent),
) -> Down {
    let (read, mut write) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel(1);
    let reader = tokio::spawn(async move {
        let mut read = BufReader::new(read);
        loop {
            let result = read_frame(&mut read).await;
            let done = result.is_err();
            if tx.send(result).await.is_err() || done {
                break;
            }
        }
    });
    // Abort the reader even when replacing this generation during a write.
    let _reader = AbortReader(reader);
    loop {
        tokio::select! {
            incoming = rx.recv() => match incoming {
                Some(Ok(frame)) => emit(LinkEvent::Frame(frame)),
                Some(Err(why)) => return why,
                None => return Down::Closed,
            },
            outgoing = out.recv() => {
                let Some(mut frame) = outgoing else { return Down::Closed; };
                frame.push(b'\n');
                match timeout(WRITE_TIMEOUT, async {
                    write.write_all(&frame).await?;
                    write.flush().await
                }).await {
                    Ok(Ok(())) => {},
                    Ok(Err(err)) => return map_io(err),
                    Err(_) => return Down::Timeout,
                }
            }
        }
    }
}

struct AbortReader(JoinHandle<()>);
impl Drop for AbortReader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn read_frame(read: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> Result<Vec<u8>, Down> {
    let mut frame = Vec::new();
    read.take((MAX_DOWN + 1) as u64)
        .read_until(b'\n', &mut frame)
        .await
        .map_err(map_io)?;
    if frame.last() == Some(&b'\n') {
        frame.pop();
        return Ok(frame);
    }
    if frame.len() > MAX_DOWN {
        Err(Down::TooLong)
    } else {
        Err(Down::Closed)
    }
}

async fn redeem(address: Address, code: &str, name: &str) -> Result<Vec<u8>, JoinError> {
    let body = serde_json::json!({"v":1, "code":code, "name":name, "role":"frontend"}).to_string();
    let head = format!(
        "POST /v1/join HTTP/1.1\r\nHost: cctg-hub\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = connect(address).await.map_err(|_| JoinError::Io)?;
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|_| JoinError::Io)?;
    stream
        .write_all(body.as_bytes())
        .await
        .map_err(|_| JoinError::Io)?;
    stream.flush().await.map_err(|_| JoinError::Io)?;
    let mut response = Vec::new();
    stream
        .take(MAX_JOIN_ANSWER + 1)
        .read_to_end(&mut response)
        .await
        .map_err(|_| JoinError::Io)?;
    if response.len() as u64 > MAX_JOIN_ANSWER {
        return Err(JoinError::BadAnswer);
    }
    let (status, start) = response_status(&response).ok_or(JoinError::BadAnswer)?;
    match status {
        200 => Ok(response.split_off(start)),
        403 => Err(JoinError::Refused),
        404 => Err(JoinError::OldHub),
        503 => Err(JoinError::Unavailable),
        n => Err(JoinError::Status(n)),
    }
}

fn response_status(response: &[u8]) -> Option<(u16, usize)> {
    let head_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?;
    let line_end = response.windows(2).position(|window| window == b"\r\n")?;
    let line = response[..line_end].strip_prefix(b"HTTP/1.1 ")?;
    let (code, tail) = line.split_at_checked(3)?;
    if !code.iter().all(u8::is_ascii_digit) || (!tail.is_empty() && tail[0] != b' ') {
        return None;
    }
    Some((std::str::from_utf8(code).ok()?.parse().ok()?, head_end + 4))
}
