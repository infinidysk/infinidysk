//! Slot, login and QUIT controls of the loopback NNTP server.
#![allow(clippy::unwrap_used, clippy::expect_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::time::Duration;

use infinidysk_testkit::{LoopbackServer, QuitReply, Refusal};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::{sleep, timeout};

struct Session {
    lines: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
}

impl Session {
    /// Connects and returns the session with its first line (greeting or refusal).
    async fn open(server: &LoopbackServer) -> (Self, String) {
        let (read, write) = TcpStream::connect(server.addr())
            .await
            .unwrap()
            .into_split();
        let mut session = Self {
            lines: BufReader::new(read).lines(),
            write,
        };
        let first = session.reply().await.unwrap();
        (session, first)
    }

    async fn send(&mut self, command: &str) {
        self.write
            .write_all(format!("{command}\r\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line, or `None` at EOF.
    async fn reply(&mut self) -> Option<String> {
        timeout(WAIT, self.lines.next_line())
            .await
            .expect("a reply in time")
            .unwrap()
    }

    async fn command(&mut self, command: &str) -> Option<String> {
        self.send(command).await;
        self.reply().await
    }
}

const WAIT: Duration = Duration::from_secs(5);

/// Waits for a server-side count that follows a client action asynchronously.
async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..500 {
        if check() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn greeting_limit_counts_slots_apart_from_sockets_and_logins() {
    let server = LoopbackServer::start_limited([], 1).await.unwrap();

    let (mut first, greeting) = Session::open(&server).await;
    assert!(greeting.starts_with("200"));
    assert_eq!(server.held_slots(), 1);
    assert_eq!(server.authenticated_connections(), 0);

    let (mut second, refusal) = Session::open(&server).await;
    assert_eq!(refusal, "502 too many connections");
    assert_eq!(second.reply().await, None);
    assert_eq!(server.limit_refusals(), 1);

    assert_eq!(
        first.command("AUTHINFO USER u").await.as_deref(),
        Some("281 authentication accepted")
    );
    assert_eq!(server.authenticated_connections(), 1);
    assert_eq!(server.held_slots(), 1);

    drop(first);
    until("the close", || server.open_connections() == 0).await;
    assert_eq!(server.held_slots(), 0);
    assert_eq!(server.authenticated_connections(), 0);
    assert_eq!(server.peak_authenticated(), 1);
}

#[tokio::test]
async fn delayed_release_refuses_until_slots_are_released() {
    let server = LoopbackServer::start_limited([], 1).await.unwrap();
    server.delay_slot_release(Duration::from_secs(60));

    let (mut first, _) = Session::open(&server).await;
    assert_eq!(
        first.command("QUIT").await.as_deref(),
        Some("205 closing connection")
    );
    until("the close", || server.open_connections() == 0).await;
    assert_eq!(
        server.held_slots(),
        1,
        "the closed connection keeps its slot"
    );

    let (_, refusal) = Session::open(&server).await;
    assert_eq!(refusal, "502 too many connections");
    assert_eq!(server.limit_refusals(), 1);

    server.release_slots();
    until("the release", || server.held_slots() == 0).await;
    let (_, greeting) = Session::open(&server).await;
    assert!(greeting.starts_with("200"));
}

#[tokio::test]
async fn delayed_release_expires_on_its_own() {
    let server = LoopbackServer::start_limited([], 1).await.unwrap();
    server.delay_slot_release(Duration::from_millis(50));

    drop(Session::open(&server).await);
    until("the delayed release", || server.held_slots() == 0).await;
    let (_, greeting) = Session::open(&server).await;
    assert!(greeting.starts_with("200"));
}

#[tokio::test]
async fn login_limit_lets_sockets_connect_and_refuses_the_extra_login() {
    let server = LoopbackServer::start([]).await.unwrap();
    let reply = "481 too many connections for this user";
    server.limit_slots(1, Refusal::Login(reply.to_owned()));

    let (mut first, greeting) = Session::open(&server).await;
    assert!(greeting.starts_with("200"));
    let (mut second, greeting) = Session::open(&server).await;
    assert!(greeting.starts_with("200"));
    assert_eq!(server.open_connections(), 2);
    assert_eq!(server.held_slots(), 0, "login limits take slots on login");

    assert_eq!(
        first.command("AUTHINFO USER u").await.as_deref(),
        Some("281 authentication accepted")
    );
    assert_eq!(
        second.command("AUTHINFO USER u").await.as_deref(),
        Some(reply)
    );
    assert_eq!(
        second.reply().await,
        None,
        "the refusal closes the connection"
    );
    assert_eq!(server.limit_refusals(), 1);
    assert_eq!(server.held_slots(), 1);
    assert_eq!(server.authenticated_connections(), 1);
}

#[tokio::test]
async fn held_login_answers_after_release() {
    let server = LoopbackServer::start([]).await.unwrap();
    let (arrived, release) = server.hold_login();

    let (mut session, _) = Session::open(&server).await;
    session.send("AUTHINFO USER u").await;
    timeout(WAIT, arrived).await.unwrap().unwrap();
    assert!(
        timeout(Duration::from_millis(50), session.reply())
            .await
            .is_err(),
        "no reply while held"
    );
    assert_eq!(server.authenticated_connections(), 0);

    release.send(()).unwrap();
    assert_eq!(
        session.reply().await.as_deref(),
        Some("281 authentication accepted")
    );
    assert_eq!(server.authenticated_connections(), 1);
}

#[tokio::test]
async fn a_held_login_gives_its_slot_back_when_the_client_hangs_up() {
    let server = LoopbackServer::start_limited([], 1).await.unwrap();
    let (arrived, _release) = server.hold_login();

    let (mut held, _) = Session::open(&server).await;
    held.send("AUTHINFO USER u").await;
    timeout(WAIT, arrived).await.unwrap().unwrap();
    drop(held);
    until("the held client close", || server.open_connections() == 0).await;

    let (_, greeting) = Session::open(&server).await;
    assert_eq!(greeting, "200 loopback ready", "the slot is free again");
}

#[tokio::test]
async fn hang_up_closes_a_connection_after_a_hung_quit() {
    let server = LoopbackServer::start([]).await.unwrap();
    server.answer_quit(QuitReply::Hang);
    let (mut hung, _) = Session::open(&server).await;
    hung.send("QUIT").await;
    until("the QUIT", || server.quit_commands() == 1).await;

    server.hang_up();
    assert_eq!(
        timeout(WAIT, hung.reply()).await.unwrap().as_deref(),
        Some("400 idle timeout")
    );
    assert_eq!(timeout(WAIT, hung.reply()).await.unwrap(), None);
}

#[tokio::test]
async fn quit_can_hang_or_answer_with_another_status() {
    let server = LoopbackServer::start([]).await.unwrap();

    server.answer_quit(QuitReply::Hang);
    let (mut hung, _) = Session::open(&server).await;
    hung.send("QUIT").await;
    until("the QUIT", || server.quit_commands() == 1).await;
    assert!(
        timeout(Duration::from_millis(50), hung.reply())
            .await
            .is_err(),
        "a hung QUIT gets no reply"
    );
    assert_eq!(server.open_connections(), 1);
    drop(hung);
    until("the client close", || server.open_connections() == 0).await;

    server.answer_quit(QuitReply::Status("400 service going away".to_owned()));
    let (mut refused, _) = Session::open(&server).await;
    assert_eq!(
        refused.command("QUIT").await.as_deref(),
        Some("400 service going away")
    );
    assert_eq!(refused.reply().await, None);
}
