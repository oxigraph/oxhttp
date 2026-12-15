use codspeed_criterion_compat::{criterion_group, criterion_main, Criterion};
use oxhttp::model::{BodyFraming, BodySource, ReceivedBody, Request, Response, Uri};
use oxhttp::{Client, Server};
use std::collections::HashSet;
use std::io::{self, Cursor, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Mutex, OnceLock};

fn spawn_server_once<B: BodySource>(
    on_request: impl Fn(&mut Request<ReceivedBody>) -> Response<B> + Send + Sync + 'static,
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
    let body = vec![16u8; 1024];

    c.bench_function("client_server_fixed_body", |b| {
        let uri = spawn_server_once(
            |request| {
                let mut body = Vec::new();
                request.body_mut().read_to_end(&mut body).unwrap();
                Response::builder().body(Cursor::new(body)).unwrap()
            },
            3457,
        );
        b.iter(|| {
            client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(body.as_slice())
                        .unwrap(),
                )
                .unwrap();
        })
    });
}

fn client_server_chunked_body(c: &mut Criterion) {
    c.bench_function("client_server_chunked_body", |b| {
        let uri = spawn_server_once(
            |request| {
                let mut body = Vec::new();
                request.body_mut().read_to_end(&mut body).unwrap();
                Response::builder().body(io::empty()).unwrap()
            },
            3458,
        );
        let client = Client::new();
        b.iter(|| {
            client
                .request(
                    Request::builder()
                        .uri(uri.clone())
                        .body(ChunkedReader::default())
                        .unwrap(),
                )
                .unwrap();
        })
    });
}

criterion_group!(
    client_server,
    client_server_no_body,
    client_server_fixed_body,
    client_server_chunked_body
);

criterion_main!(client_server);

#[derive(Default)]
struct ChunkedReader {
    counter: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.counter >= 10 {
            return Ok(0);
        }
        self.counter += 1;
        buf.fill(12);
        Ok(buf.len())
    }
}

impl BodySource for ChunkedReader {
    fn framing(&self) -> BodyFraming<'_> {
        BodyFraming::Chunked { trailers: None }
    }
}
