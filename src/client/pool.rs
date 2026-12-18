use super::stream::ConnectionReader;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Result};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const GLOBAL_LIMIT: usize = 64;
const ORIGIN_LIMIT: usize = 8;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(PartialEq, Eq)]
pub(super) struct Origin<'a> {
    pub(super) secure: bool,
    pub(super) host: Cow<'a, str>,
    pub(super) port: u16,
}

impl Origin<'_> {
    fn owned(&self) -> Origin<'static> {
        Origin {
            secure: self.secure,
            host: Cow::Owned(self.host.to_string()),
            port: self.port,
        }
    }
}

#[derive(Default)]
pub(super) struct Pool(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    in_use: Vec<Ticket>,
    idle: VecDeque<Idle>,
    waiters: VecDeque<Ticket>,
    next_ticket: u64,
    reaping: bool,
    closed: bool,
}

struct Ticket {
    id: u64,
    origin: Origin<'static>,
}

struct Idle {
    origin: Origin<'static>,
    connection: Connection,
    since: Instant,
}

struct Connection {
    reader: ConnectionReader,
    timeout: Option<Duration>,
}

impl Pool {
    pub(super) fn acquire(&self, origin: &Origin<'_>, timeout: Option<Duration>) -> Result<Lease> {
        let mut state = self.0.lock();
        let id = state.next_ticket;
        state.next_ticket += 1;
        if state.waiters.is_empty() && state.can_checkout(origin) {
            return Ok(self.0.checkout(&mut state, id, origin));
        }
        let start = Instant::now();
        state.waiters.push_back(Ticket {
            id,
            origin: origin.owned(),
        });
        loop {
            if let Some(index) = state.oldest_eligible() {
                if state.waiters[index].id == id {
                    let waiter = state.waiters.remove(index).unwrap();
                    let lease = self.0.checkout(&mut state, id, &waiter.origin);
                    self.0.notify_waiters(&state);
                    return Ok(lease);
                }
            }
            state = if let Some(timeout) = timeout {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    state.waiters.retain(|waiter| waiter.id != id);
                    self.0.notify_waiters(&state);
                    return Err(Error::new(
                        ErrorKind::TimedOut,
                        "Timed out waiting for an HTTP connection",
                    ));
                }
                self.0.changed.wait_timeout(state, remaining).unwrap().0
            } else {
                self.0.changed.wait(state).unwrap()
            };
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        state.idle.clear();
        self.0.changed.notify_all();
    }
}

impl State {
    fn can_checkout(&self, origin: &Origin<'_>) -> bool {
        // Idle sockets can be evicted to make room.
        self.in_use.len() < GLOBAL_LIMIT
            && self
                .in_use
                .iter()
                .filter(|active| &active.origin == origin)
                .count()
                < ORIGIN_LIMIT
    }

    fn oldest_eligible(&self) -> Option<usize> {
        if self.in_use.len() >= GLOBAL_LIMIT {
            return None;
        }
        self.waiters
            .iter()
            .position(|waiter| self.can_checkout(&waiter.origin))
    }

    fn evict_expired(&mut self) {
        while self
            .idle
            .front()
            .is_some_and(|idle| idle.since.elapsed() >= IDLE_TIMEOUT)
        {
            self.idle.pop_front();
        }
    }

    fn remove_checkout(&mut self, ticket: u64) -> Origin<'static> {
        let index = self
            .in_use
            .iter()
            .position(|entry| entry.id == ticket)
            .unwrap();
        self.in_use.swap_remove(index).origin
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn checkout(self: &Arc<Self>, state: &mut State, id: u64, origin: &Origin<'_>) -> Lease {
        state.evict_expired();
        let (origin, connection) =
            if let Some(index) = state.idle.iter().rposition(|idle| &idle.origin == origin) {
                let idle = state.idle.remove(index).unwrap();
                (idle.origin, Some(idle.connection))
            } else {
                if state.in_use.len() + state.idle.len() >= GLOBAL_LIMIT {
                    state.idle.pop_front();
                }
                (origin.owned(), None)
            };
        state.in_use.push(Ticket { id, origin });
        Lease {
            pool: Arc::clone(self),
            ticket: Some(id),
            connection,
        }
    }

    fn notify_waiters(&self, state: &State) {
        if !state.waiters.is_empty() {
            self.changed.notify_all();
        }
    }

    fn reap(self: Arc<Self>) {
        let mut state = self.lock();
        loop {
            state.evict_expired();
            let Some(since) = state.idle.front().map(|idle| idle.since) else {
                state.reaping = false;
                return;
            };
            state = self
                .changed
                .wait_timeout(state, IDLE_TIMEOUT.saturating_sub(since.elapsed()))
                .unwrap()
                .0;
        }
    }

    fn start_reaper(self: &Arc<Self>, state: &mut State) {
        if !state.reaping {
            let pool = Arc::clone(self);
            state.reaping = thread::Builder::new()
                .name("oxhttp-idle".into())
                .spawn(move || pool.reap())
                .is_ok();
            if !state.reaping {
                state.idle.clear();
            }
        }
    }
}

pub(super) struct Lease {
    pool: Arc<Shared>,
    ticket: Option<u64>,
    connection: Option<Connection>,
}

impl Lease {
    pub(super) fn prepare(
        &mut self,
        timeout: Option<Duration>,
        connect: impl FnOnce() -> Result<ConnectionReader>,
    ) -> Result<bool> {
        if let Some(connection) = &mut self.connection {
            if connection.reader.is_idle_tcp_usable() {
                if connection.timeout != timeout {
                    connection.reader.set_timeouts(timeout)?;
                    connection.timeout = timeout;
                }
                return Ok(true);
            }
        }
        self.connection = None;
        self.connection = Some(Connection {
            reader: connect()?,
            timeout,
        });
        Ok(false)
    }

    pub(super) fn reader_mut(&mut self) -> Option<&mut ConnectionReader> {
        self.connection
            .as_mut()
            .map(|connection| &mut connection.reader)
    }

    pub(super) fn finish(&mut self, reuse: bool) {
        // Close before handing capacity to another request.
        let connection = self
            .connection
            .take()
            .filter(|connection| reuse && connection.reader.buffer().is_empty());
        if let Some(ticket) = self.ticket.take() {
            let mut state = self.pool.lock();
            let origin = state.remove_checkout(ticket);
            if let Some(connection) = connection {
                if !state.closed {
                    state.idle.push_back(Idle {
                        origin,
                        connection,
                        since: Instant::now(),
                    });
                    self.pool.start_reaper(&mut state);
                }
            }
            self.pool.notify_waiters(&state);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn origin(port: u16) -> Origin<'static> {
        Origin {
            secure: false,
            host: "localhost".into(),
            port,
        }
    }

    fn reserve(pool: &Pool, origin: &Origin<'_>) -> Lease {
        let lease = pool.acquire(origin, Some(TIMEOUT)).unwrap();
        assert!(lease.connection.is_none());
        lease
    }

    #[test]
    fn schedules_oldest_eligible_waiter_within_both_limits() {
        let pool = Pool::default();
        let same_origin = origin(1000);
        let mut same: Vec<_> = (0..ORIGIN_LIMIT)
            .map(|_| reserve(&pool, &same_origin))
            .collect();
        let mut other: Vec<_> = (ORIGIN_LIMIT..GLOBAL_LIMIT)
            .map(|port| reserve(&pool, &origin(u16::try_from(port).unwrap())))
            .collect();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            for (order, port) in [1000, 1001, 1002, 1000].into_iter().enumerate() {
                let send = send.clone();
                let pool = &pool;
                scope.spawn(move || {
                    send.send((order, reserve(pool, &origin(port)))).unwrap();
                });
                let start = Instant::now();
                while pool.0.lock().waiters.len() != order + 1 {
                    assert!(start.elapsed() < TIMEOUT);
                    thread::yield_now();
                }
            }

            let assert_blocked = |port| {
                assert!(matches!(
                    pool.acquire(&origin(port), Some(Duration::ZERO)),
                    Err(error) if error.kind() == ErrorKind::TimedOut
                ));
            };
            let finish = |expected| {
                let (order, lease) = receive.recv_timeout(TIMEOUT).unwrap();
                assert_eq!(order, expected);
                drop(lease);
            };
            assert_blocked(1003);
            drop(other.pop());
            finish(1);
            finish(2);
            assert_blocked(1000);
            drop(same.pop());
            finish(0);
            finish(3);
        });
    }

    #[test]
    fn reuses_newest_idle_socket_and_evicts_expired_sockets() -> Result<()> {
        let pool = Pool::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let origin = origin(address.port());
        let open = || -> Result<(Lease, TcpStream)> {
            let mut lease = reserve(&pool, &origin);
            lease.prepare(Some(TIMEOUT), || {
                Ok(ConnectionReader::from_tcp(TcpStream::connect(address)?))
            })?;
            let (peer, _) = listener.accept()?;
            Ok((lease, peer))
        };
        let (mut first, first_peer) = open()?;
        let (mut second, second_peer) = open()?;
        // Release in reverse creation order to test ordering by idle time.
        second.finish(true);
        first.finish(true);
        let first_address = first_peer.peer_addr()?;
        let second_address = second_peer.peer_addr()?;
        for expected_address in [first_address, second_address] {
            let mut lease = pool.acquire(&origin, Some(TIMEOUT))?;
            let changed_timeout = Some(Duration::from_secs(1));
            assert!(lease.prepare(changed_timeout, || unreachable!())?);
            let stream = lease.reader_mut().unwrap().tcp_stream();
            assert_eq!(stream.local_addr()?, expected_address);
            assert_eq!(stream.read_timeout()?, changed_timeout);
            assert_eq!(stream.write_timeout()?, changed_timeout);
        }

        // Observe eviction closing the socket without requiring another checkout.
        let (mut lease, mut peer) = open()?;
        peer.set_read_timeout(Some(TIMEOUT))?;
        lease.finish(true);
        pool.0.lock().idle[0].since = Instant::now() - IDLE_TIMEOUT;
        pool.0.changed.notify_all();
        assert_eq!(peer.read(&mut [0])?, 0);
        Ok(())
    }
}
