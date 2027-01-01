//! Real reqwest, with a listener owned and polled by each test.
use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

// Each benchmark owns one current-thread runtime. Count payload bytes
// successfully handed to the socket, excluding HTTP framing.
thread_local! {
    static PAYLOAD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn payload() -> usize {
    PAYLOAD.get()
}

pub(crate) struct Fixture {
    listener: TcpListener,
    pub url: Url,
    requests: AtomicUsize,
}

impl Fixture {
    pub async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/private?key=SECRET&q=RAW&signature=SIGNED",
            listener.local_addr().unwrap()
        );
        Self {
            listener,
            url: url.parse().unwrap(),
            requests: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }

    pub async fn accept(&self) -> TcpStream {
        self.accept_path().await.0
    }

    pub async fn accept_path(&self) -> (TcpStream, String) {
        let (mut socket, _) = self.listener.accept().await.unwrap();
        let path = self.request(&mut socket).await;
        (socket, path)
    }

    pub async fn request(&self, socket: &mut TcpStream) -> String {
        let mut bytes = [0; 4096];
        let mut used = 0;
        while !bytes[..used].ends_with(b"\r\n\r\n") {
            let n = socket.read(&mut bytes[used..]).await.unwrap();
            assert!(n > 0);
            used += n;
        }
        self.requests.fetch_add(1, Ordering::Relaxed);
        let request = std::str::from_utf8(&bytes[..used]).unwrap();
        let line = request.lines().next().unwrap();
        line.strip_prefix("GET ")
            .unwrap()
            .strip_suffix(" HTTP/1.1")
            .unwrap()
            .to_owned()
    }

    pub async fn stall(&self) -> TcpStream {
        let mut socket = self.accept().await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{",
            GOOD.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        PAYLOAD.set(payload() + 1);
        socket
    }

    pub(crate) async fn lookup(&self, client: &Client, kind: Kind) -> Result<u32> {
        client
            .run(kind, async |op| {
                let page = op.page::<Item>(&self.url).await?;
                Ok(page.items[0].number)
            })
            .await
    }
}

pub(crate) async fn closed(mut socket: TcpStream) {
    let mut buf = [0; 1];
    let result = time::timeout(Duration::from_secs(2), socket.read(&mut buf))
        .await
        .unwrap();
    match result {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        _ => panic!("expected the cancelled connection to close"),
    }
}

pub(crate) async fn complete(mut socket: TcpStream) {
    socket.write_all(&GOOD.as_bytes()[1..]).await.unwrap();
}

pub(crate) async fn respond(socket: &mut TcpStream, close: bool) {
    body(socket, GOOD, close).await;
}

pub(crate) async fn body(socket: &mut TcpStream, json: &str, close: bool) {
    let connection = if close { "Connection: close\r\n" } else { "" };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{connection}\r\n{json}",
        json.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    PAYLOAD.set(payload() + json.len());
}

#[tokio::test]
async fn reuses_one_connection_and_never_replays_a_dropped_search() {
    let fixture = Fixture::new().await;
    let client = Client::new().unwrap();
    let server = async {
        let mut socket = fixture.accept().await;
        respond(&mut socket, false).await;
        fixture.request(&mut socket).await;
        respond(&mut socket, false).await;
        fixture.request(&mut socket).await;
        // Drop a pooled connection after receiving the entire search.
    };
    let driver = async {
        for _ in 0..2 {
            assert_eq!(fixture.lookup(&client, Kind::Lookup).await, Ok(7));
        }
        let error = fixture.lookup(&client, Kind::Search).await.unwrap_err();
        assert_eq!(error, Error::Transport);
        assert_redacted(error);
    };
    time::timeout(READ_TIMEOUT, async { tokio::join!(server, driver) })
        .await
        .unwrap();
    assert_eq!(fixture.calls(), 3);
    client.assert_idle();
}

async fn exchange(bytes: &[u8]) -> Result<u32> {
    let fixture = Fixture::new().await;
    let client = Client::new().unwrap();
    let server = async {
        let mut socket = fixture.accept().await;
        socket.write_all(bytes).await.unwrap();
    };
    let (result, ()) = time::timeout(READ_TIMEOUT, async {
        tokio::join!(fixture.lookup(&client, Kind::Lookup), server)
    })
    .await
    .unwrap();
    assert_eq!(fixture.calls(), 1);
    if let Err(error) = result {
        assert_redacted(error);
    }
    client.assert_idle();
    result
}

#[tokio::test]
async fn rejects_truncation_redirects_and_invalid_json_on_the_wire() {
    for (reply, error) in [
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nSECRET",
            Error::Transport,
        ),
        ("HTTP/1.1 200 OK\r\n\r\nSECRET", Error::Malformed),
        (
            "HTTP/1.1 302 Found\r\nLocation: /SIGNED\r\nContent-Length: 0\r\n\r\n",
            Error::Rejected,
        ),
        (
            "HTTP/1.1 403 Forbidden\r\n\r\n{\"error\":{\"errors\":[{\"reason\":\"quotaExceeded\"}]}}",
            Error::Quota,
        ),
        (
            "HTTP/1.1 429 Slow\r\nRetry-After: 20\r\n\r\nSECRET",
            Error::Throttled,
        ),
    ] {
        assert_eq!(exchange(reply.as_bytes()).await, Err(error));
    }
}

#[tokio::test]
async fn enforces_the_byte_cap_during_fixed_chunked_and_close_delimited_reads() {
    let declared = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    assert_eq!(exchange(declared.as_bytes()).await, Err(Error::TooLarge));
    let padded = GOOD.to_owned() + &" ".repeat(MAX_BODY - GOOD.len());
    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{MAX_BODY:x}\r\n{padded}\r\n"
    );
    assert_eq!(
        exchange(format!("{chunked}0\r\n\r\n").as_bytes()).await,
        Ok(7)
    );
    // A final byte of legal JSON whitespace must still trip the limit.
    for message in [
        format!("{chunked}1\r\n \r\n0\r\n\r\n"),
        format!("HTTP/1.1 200 OK\r\n\r\n{padded} "),
    ] {
        assert_eq!(exchange(message.as_bytes()).await, Err(Error::TooLarge));
    }
}

#[tokio::test]
async fn slow_headers_and_stalled_body_use_only_one_retry_in_total() {
    let client = Client::new().unwrap();
    let fixture = Fixture::new().await;
    let server = async {
        let headers = fixture.accept().await;
        let body = fixture.stall().await;
        (headers, body)
    };
    let start = Instant::now();
    let driver = async {
        let result = fixture.lookup(&client, Kind::Lookup).await;
        assert_eq!(result, Err(Error::ReadTimeout));
        assert!((2 * READ_TIMEOUT..INTERACTIVE).contains(&start.elapsed()));
    };
    let ((headers, body), ()) = time::timeout(INTERACTIVE, async { tokio::join!(server, driver) })
        .await
        .unwrap();
    tokio::join!(closed(headers), closed(body));
    assert_eq!(fixture.calls(), 2);
    client.assert_idle();
}

#[tokio::test]
async fn a_failed_refresh_drops_the_in_flight_sibling_before_returning() {
    let fixture = Fixture::new().await;
    let client = Client::new().unwrap();
    let server = async {
        let stalled = fixture.stall().await;
        let mut other = fixture.accept().await;
        other
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        closed(stalled).await;
    };
    let driver = async {
        let result = client
            .refresh(
                async |op| op.page::<Item>(&fixture.url).await,
                async |op| op.page::<Item>(&fixture.url).await,
            )
            .await;
        assert!(matches!(result, Err(Error::Denied)));
        client.assert_idle();
    };
    time::timeout(READ_TIMEOUT, async { tokio::join!(server, driver) })
        .await
        .unwrap();
    assert_eq!(fixture.calls(), 2);
}
