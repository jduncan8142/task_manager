// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm-mcp` over HTTP, for clients that cannot start it themselves. Off
//! unless asked for, and only on this machine's own address: what lets
//! others reach it, and the TLS they need, is a proxy or a tunnel that the
//! user puts in front (ADR 0019).
//!
//! Every request has to carry the token, also those of this machine: any
//! user of it can reach the port. What comes without it is answered before
//! its body is read, and a request that a web page makes is refused, token
//! or not.

use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{ALLOW, AUTHORIZATION, CONNECTION, HeaderMap, RETRY_AFTER, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout};

use crate::{MAX_MESSAGE_BYTES, Setup, say, tools};

/// Where the server is, below its address.
pub const PATH: &str = "/mcp";
/// Fewest characters of a token: as many as 16 random bytes have in hex.
const SHORTEST_TOKEN: usize = 32;
const LONGEST_TOKEN: usize = 4096;
/// Most connections open at once. More are closed unanswered.
const CONNECTIONS: usize = 64;
/// How long a client may take to say what it wants: its headers, the pause
/// before the next request's, and the body.
const PATIENCE: Duration = Duration::from_secs(15);
/// Requests that may come at once, and how often there may be one more.
const BURST: u32 = 60;
const ANOTHER: Duration = Duration::from_millis(500);
/// How often it is said at most that requests were refused.
const REFUSALS_SAID: Duration = Duration::from_secs(60);

/// What a client has to know. It is never printed.
#[derive(Clone)]
pub struct Token(Vec<u8>);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token")
    }
}

impl Token {
    /// The one in `path`, which nobody else may read or change.
    pub fn read(path: &Path) -> Result<Self, String> {
        let named = |why: &str| format!("the token in {}: {why}", path.display());
        let file = File::open(path).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => named(
                "there is no such file, and nothing is served over HTTP without a token. \
                 Make one with: (umask 077; openssl rand -hex 32 > FILE)",
            ),
            _ => named(&error.to_string()),
        })?;
        let about = file.metadata().map_err(|error| named(&error.to_string()))?;
        if !about.is_file() {
            return Err(named("this is not a file"));
        }
        if about.mode() & 0o077 != 0 {
            return Err(named("others may read or change it: chmod 600 it"));
        }
        let mut text = Vec::new();
        file.take(LONGEST_TOKEN as u64 + 2)
            .read_to_end(&mut text)
            .map_err(|error| named(&error.to_string()))?;
        Self::new(text.trim_ascii()).map_err(|why| named(&why))
    }

    fn new(token: &[u8]) -> Result<Self, String> {
        if !(SHORTEST_TOKEN..=LONGEST_TOKEN).contains(&token.len()) {
            return Err(format!(
                "a token has {SHORTEST_TOKEN} to {LONGEST_TOKEN} characters"
            ));
        }
        if !token.iter().all(u8::is_ascii_graphic) {
            return Err("a token is one word of ASCII".to_owned());
        }
        Ok(Self(token.to_owned()))
    }

    /// Whether a request carries it: once, as `Authorization: Bearer`.
    fn is_in(&self, headers: &HeaderMap) -> bool {
        let mut given = headers.get_all(AUTHORIZATION).iter();
        let (Some(only), None) = (given.next(), given.next()) else {
            return false;
        };
        let Some((scheme, token)) = only.as_bytes().split_at_checked(7) else {
            return false;
        };
        scheme.eq_ignore_ascii_case(b"bearer ") && self.is(token)
    }

    /// Takes as long whichever character is wrong.
    fn is(&self, token: &[u8]) -> bool {
        let pairs = self.0.iter().zip(token);
        let differ = pairs.fold(0, |differ, (a, b)| std::hint::black_box(differ | (a ^ b)));
        self.0.len() == token.len() && differ == 0
    }
}

/// A budget of requests: [`BURST`] at once, and one more each [`ANOTHER`].
struct Budget {
    left: u32,
    since: Instant,
}

impl Budget {
    fn new(now: Instant) -> Self {
        let left = BURST;
        Self { left, since: now }
    }

    fn take(&mut self, now: Instant) -> bool {
        let earned = (now - self.since).as_millis() / ANOTHER.as_millis();
        let earned = u32::try_from(earned).unwrap_or(BURST).min(BURST);
        self.since += ANOTHER * earned;
        self.left = (self.left + earned).min(BURST);
        if self.left == BURST {
            self.since = now;
        }
        let some = self.left > 0;
        self.left = self.left.saturating_sub(1);
        some
    }
}

/// Counts what was refused, and says so now and then: whoever can reach
/// the port must not be able to fill the log.
#[derive(Default)]
struct Refused {
    count: u64,
    said: Option<Instant>,
}

impl Refused {
    fn another(&mut self, why: &str, now: Instant) -> Option<String> {
        self.count += 1;
        if self.said.is_some_and(|said| now - said < REFUSALS_SAID) {
            return None;
        }
        self.said = Some(now);
        let count = std::mem::take(&mut self.count);
        Some(format!("refused {count} since last said; now: {why}"))
    }
}

type Answer = Response<BoxBody<Bytes, Infallible>>;

struct Gate {
    token: Token,
    budget: Mutex<Budget>,
    refused: Mutex<Refused>,
    service: StreamableHttpService<tools::Server, NeverSessionManager>,
}

/// The port on this machine's own address.
pub async fn listen(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await
}

/// Serves whoever has `token`, until it is stopped. `names` are those under
/// which a proxy passes requests on, besides this machine's own.
pub async fn serve(setup: Setup, listener: TcpListener, token: Token, names: Vec<String>) {
    let own = ["localhost", "127.0.0.1"].map(str::to_owned);
    // No sessions: each request stands alone, so there is nothing to keep
    // for a client that went away. No page of a web site is a client.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_MESSAGE_BYTES)
        .with_allowed_hosts(own.into_iter().chain(names))
        .enforce_origin_validation();
    // One server for all: they share its limits.
    let server = tools::Server::logging(setup);
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let gate = Arc::new(Gate {
        token,
        budget: Mutex::new(Budget::new(Instant::now())),
        refused: Mutex::default(),
        service,
    });
    let connections = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Out of files, most likely: some will be closed.
                gate.refuse(&error.to_string());
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(place) = Arc::clone(&connections).try_acquire_owned() else {
            gate.refuse("too many connections");
            continue;
        };
        let gate = Arc::clone(&gate);
        tokio::spawn(async move {
            let answer = service_fn(|request| {
                let gate = Arc::clone(&gate);
                async move { Ok::<_, Infallible>(gate.answer(request).await) }
            });
            // A connection that breaks is the client's to make again.
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(PATIENCE)
                .max_buf_size(1 << 15)
                .serve_connection(TokioIo::new(stream), answer)
                .await;
            drop(place);
        });
    }
}

impl Gate {
    async fn answer(&self, request: Request<Incoming>) -> Answer {
        if !self.token.is_in(request.headers()) {
            self.refuse("a request without the token");
            let mut answer = plain(StatusCode::UNAUTHORIZED, "This needs the bearer token.\n");
            let headers = answer.headers_mut();
            headers.insert(WWW_AUTHENTICATE, "Bearer".parse().expect("a header"));
            return answer;
        }
        if request.uri().path() != PATH {
            return plain(StatusCode::NOT_FOUND, "The server is at /mcp.\n");
        }
        if request.method() != hyper::Method::POST {
            let mut answer = plain(StatusCode::METHOD_NOT_ALLOWED, "This takes POST.\n");
            let headers = answer.headers_mut();
            headers.insert(ALLOW, "POST".parse().expect("a header"));
            return answer;
        }
        let budget = lock(&self.budget).take(Instant::now());
        if !budget {
            self.refuse("too many requests");
            let mut answer = plain(StatusCode::TOO_MANY_REQUESTS, "Too many requests.\n");
            let headers = answer.headers_mut();
            headers.insert(RETRY_AFTER, "1".parse().expect("a header"));
            return answer;
        }
        let (about, body) = request.into_parts();
        let body = Limited::new(body, MAX_MESSAGE_BYTES).collect();
        let body = match timeout(PATIENCE, body).await {
            Ok(Ok(body)) => Full::new(body.to_bytes()),
            Ok(Err(_)) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "Too long a request.\n"),
            Err(_) => return plain(StatusCode::REQUEST_TIMEOUT, "Too slow a request.\n"),
        };
        let answer = self.service.handle(Request::from_parts(about, body)).await;
        if answer.status() == StatusCode::FORBIDDEN {
            self.refuse("a request by another name (--public-name), or by a web page");
        }
        answer
    }

    fn refuse(&self, why: &str) {
        if let Some(line) = lock(&self.refused).another(why, Instant::now()) {
            say(&line);
        }
    }
}

/// An answer that ends the connection: what is left of the request is not
/// read.
fn plain(status: StatusCode, text: &'static str) -> Answer {
    let mut answer = Response::new(Full::new(Bytes::from(text)).boxed());
    *answer.status_mut() = status;
    let headers = answer.headers_mut();
    headers.insert(CONNECTION, "close".parse().expect("a header"));
    answer
}

fn lock<T>(what: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_token_is_long_and_nobody_elses() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("token");
        let read = |text: &str, mode| {
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            Token::read(&path)
        };
        assert!(
            read(&format!("{TOKEN}\n"), 0o600)
                .unwrap()
                .is(TOKEN.as_bytes())
        );
        assert!(read(TOKEN, 0o400).is_ok());
        for (text, mode) in [
            (TOKEN, 0o640),
            (TOKEN, 0o604),
            ("", 0o600),
            (&TOKEN[1..], 0o600),
            (&format!("{TOKEN} x"), 0o600),
            (&format!("{TOKEN}é"), 0o600),
            (&TOKEN.repeat(200), 0o600),
        ] {
            let error = read(text, mode).unwrap_err();
            assert!(!error.contains(&TOKEN[1..]), "{error}");
        }
        assert!(Token::read(dir.path()).is_err());
        let none = Token::read(&dir.path().join("none")).unwrap_err();
        assert!(none.contains("openssl rand"), "{none}");
        assert_eq!(format!("{:?}", Token(TOKEN.into())), "Token");
    }

    #[test]
    fn only_the_token_itself_is_taken_and_only_once() {
        let token = Token::new(TOKEN.as_bytes()).unwrap();
        let is_in = |values: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(AUTHORIZATION, value.parse().unwrap());
            }
            token.is_in(&headers)
        };
        let right = format!("Bearer {TOKEN}");
        assert!(is_in(&[&right]));
        assert!(is_in(&[&format!("bearer {TOKEN}")]));
        assert!(!is_in(&[]));
        assert!(!is_in(&[&right, &right]));
        for wrong in [
            "",
            "Bearer",
            "Bearer ",
            TOKEN,
            &right[..38],
            &format!("{right}0"),
        ] {
            assert!(!is_in(&[wrong]), "{wrong}");
        }
        assert!(!is_in(&[&right.replace('0', "1")]));
        assert!(!is_in(&[&right.replace("Bearer", "Basic ")]));
    }

    #[test]
    fn requests_have_a_budget_that_fills_again() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        let took = |budget: &mut Budget, now| (0..200).filter(|_| budget.take(now)).count();
        assert_eq!(took(&mut budget, start), 60);
        assert_eq!(took(&mut budget, start + Duration::from_millis(400)), 0);
        assert_eq!(took(&mut budget, start + Duration::from_millis(1100)), 2);
        assert_eq!(took(&mut budget, start + Duration::from_secs(3600)), 60);
    }

    #[test]
    fn refusals_are_said_once_a_minute() {
        let start = Instant::now();
        let mut refused = Refused::default();
        assert!(
            refused
                .another("x", start)
                .unwrap()
                .starts_with("refused 1 ")
        );
        let mut later = |s| refused.another("x", start + Duration::from_secs(s));
        assert_eq!((later(1), later(59)), (None, None));
        assert!(later(60).unwrap().starts_with("refused 3 "));
    }
}
