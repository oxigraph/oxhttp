use codspeed_criterion_compat::{criterion_group, criterion_main, Criterion};
use http::{HeaderMap, HeaderValue};
use oxhttp::client::Client;
use oxhttp::model::{
    BodyFraming, BodySource, ReceivedRequestBody, Request, Response, StatusCode, Uri,
};
use oxhttp::server::Server;
use std::cmp::min;
use std::collections::HashSet;
use std::io::{self, Cursor, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Mutex, OnceLock};

fn spawn_server_once<B: BodySource>(
    on_request: impl Fn(Request<ReceivedRequestBody>) -> Response<B> + Send + Sync + 'static,
    port: u16,
) -> Uri {
    static SERVERS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let mut servers = SERVERS.get_or_init(Mutex::default).lock().unwrap();
    if !servers.contains(&port) {
        Server::new(on_request)
            .bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .spawn()
            .unwrap();
        servers.insert(port);
    }
    Uri::try_from(format!("http://localhost:{port}")).unwrap()
}

fn client_server_no_body(c: &mut Criterion) {
    let client = Client::new();

    c.bench_function("client_server_no_body", |b| {
        let uri = spawn_server_once(|_| Response::builder().body(io::empty()).unwrap(), 3456);
        b.iter(|| {
            client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(io::empty())
                        .unwrap(),
                )
                .unwrap();
        })
    });
}

fn client_server_fixed_body(c: &mut Criterion) {
    let client = Client::new();
    let body = vec![16u8; 65536];

    c.bench_function("client_server_fixed_body", |b| {
        let uri = spawn_server_once(
            |request| {
                let body = request.into_body().to_vec().unwrap();
                Response::builder().body(Cursor::new(body)).unwrap()
            },
            3457,
        );
        b.iter(|| {
            let mut response = client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(body.as_slice())
                        .unwrap(),
                )
                .unwrap();
            let bytes = io::copy(response.body_mut(), &mut io::sink()).unwrap();
            assert_eq!(bytes, 65536);
        })
    });
}

fn client_server_chunked_body(c: &mut Criterion) {
    c.bench_function("client_server_chunked_body", |b| {
        let uri = spawn_server_once(
            |mut request| {
                let mut body = Vec::new();
                request.body_mut().read_to_end(&mut body).unwrap();
                Response::builder().body(ChunkedReader::new()).unwrap()
            },
            3458,
        );
        let client = Client::new();
        b.iter(|| {
            let mut response = client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(ChunkedReader::new())
                        .unwrap(),
                )
                .unwrap();
            let bytes = io::copy(response.body_mut(), &mut io::sink()).unwrap();
            assert_eq!(bytes, 65536);
        })
    });
}

fn client_server_keep_alive(c: &mut Criterion) {
    c.bench_function("client_server_keep_alive", |b| {
        let uri = spawn_server_once(
            |_| {
                Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(io::empty())
                    .unwrap()
            },
            3459,
        );
        let client = Client::new();
        let exchange = || {
            let response = client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(io::empty())
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        };

        // Prime the connection before timing once the client supports reuse.
        exchange();
        b.iter(exchange);
    });
}

criterion_group!(
    client_server,
    client_server_no_body,
    client_server_fixed_body,
    client_server_chunked_body,
    client_server_keep_alive,
);

criterion_main!(client_server);

struct ChunkedReader {
    remaining: usize,
    trailers: HeaderMap,
}

impl ChunkedReader {
    fn new() -> Self {
        let mut trailers = HeaderMap::new();
        trailers.append("foo", HeaderValue::from_static("bar"));
        Self {
            remaining: 65536,
            trailers,
        }
    }
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let filled_len = min(min(buf.len(), 1024), self.remaining);
        buf[..filled_len].fill(12);
        self.remaining -= filled_len;
        Ok(filled_len)
    }
}

impl BodySource for ChunkedReader {
    fn framing(&self) -> BodyFraming<'_> {
        BodyFraming::Chunked {
            trailers: Some(&self.trailers),
        }
    }
}
