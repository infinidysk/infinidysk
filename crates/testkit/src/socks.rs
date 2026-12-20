use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

use crate::net::{LISTEN, TcpListener, TcpStream};

/// How long the proxy waits for the provider to speak first after CONNECT; what it
/// sends in that time goes out in the same write as the CONNECT reply.
const GREETING_WAIT: Duration = Duration::from_millis(100);

/// What a [`SocksProxy`] does.
#[derive(Clone, Debug, Default)]
pub struct SocksConfig {
    /// Where each CONNECT destination, as `host:port` (`[v6]:port` for IPv6), goes.
    /// Other destinations get reply 4, host unreachable.
    pub routes: HashMap<String, SocketAddr>,
    /// Username and password the proxy requires; `None` takes clients without a login.
    pub login: Option<(String, String)>,
    /// Answers every CONNECT with this reply code instead of opening a tunnel.
    pub refuse: Option<u8>,
    /// Never answers the client's greeting.
    pub stall: bool,
    /// Answers the client's greeting with garbage.
    pub malformed: bool,
    /// Picks no login whenever the client offers it, even with a `login` set.
    pub anonymous: bool,
}

/// SOCKS5 proxy for tests, on `127.0.0.1` or on every address of its host in a simulation.
/// Opens tunnels to the addresses its routes name, records every CONNECT destination, and
/// sends the CONNECT reply together with whatever the provider says first. Stops accepting
/// when dropped.
pub struct SocksProxy {
    addr: SocketAddr,
    config: Arc<SocksConfig>,
    accept: Mutex<Option<JoinHandle<()>>>,
    accepted: Arc<AtomicUsize>,
    connects: Arc<Mutex<Vec<String>>>,
    /// Hangs up on every new connection.
    down: Arc<AtomicBool>,
}

impl SocksProxy {
    pub async fn start(config: SocksConfig) -> io::Result<Self> {
        let listener = TcpListener::bind((LISTEN, 0)).await?;
        let proxy = Self {
            addr: listener.local_addr()?,
            config: Arc::new(config),
            accept: Mutex::new(None),
            accepted: Arc::default(),
            connects: Arc::default(),
            down: Arc::default(),
        };
        proxy.listen(listener);
        Ok(proxy)
    }

    /// A proxy that sends `name:port` to `to`.
    pub async fn routing(name: &str, port: u16, to: SocketAddr) -> io::Result<Self> {
        Self::start(SocksConfig {
            routes: HashMap::from([(format!("{name}:{port}"), to)]),
            ..SocksConfig::default()
        })
        .await
    }

    fn listen(&self, listener: TcpListener) {
        let config = Arc::clone(&self.config);
        let accepted = Arc::clone(&self.accepted);
        let connects = Arc::clone(&self.connects);
        let down = Arc::clone(&self.down);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                if down.load(Ordering::SeqCst) {
                    continue;
                }
                let config = Arc::clone(&config);
                let connects = Arc::clone(&connects);
                // A failed tunnel only affects the test that owns it.
                tokio::spawn(async move { tunnel(stream, &config, &connects).await });
            }
        });
        if let Some(old) = self
            .accept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(task)
        {
            old.abort();
        }
    }

    /// Hangs up on every new connection, keeping the port; open tunnels keep working.
    pub fn refuse(&self) {
        self.down.store(true, Ordering::SeqCst);
    }

    /// Opens tunnels again after [`refuse`](Self::refuse).
    pub fn resume(&self) {
        self.down.store(false, Ordering::SeqCst);
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// TCP connections accepted.
    #[must_use]
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Every CONNECT destination asked for, in order, as `host:port`.
    #[must_use]
    pub fn connects(&self) -> Vec<String> {
        self.connects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for SocksProxy {
    fn drop(&mut self) {
        if let Some(accept) = self
            .accept
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            accept.abort();
        }
    }
}

async fn tunnel(
    mut client: TcpStream,
    config: &SocksConfig,
    connects: &Mutex<Vec<String>>,
) -> io::Result<()> {
    let mut head = [0; 2];
    client.read_exact(&mut head).await?;
    let mut methods = vec![0; usize::from(head[1])];
    client.read_exact(&mut methods).await?;
    if config.stall {
        std::future::pending::<()>().await;
    }
    if config.malformed {
        return client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
    }
    let anonymous = config.anonymous && methods.contains(&0);
    let method = if config.login.is_some() && !anonymous {
        2
    } else {
        0
    };
    if !methods.contains(&method) {
        return client.write_all(&[5, 0xFF]).await;
    }
    client.write_all(&[5, method]).await?;
    if let Some((user, password)) = config.login.as_ref().filter(|_| method == 2) {
        let field = |len: usize| vec![0; len];
        let mut version_len = [0; 2];
        client.read_exact(&mut version_len).await?;
        let mut got_user = field(usize::from(version_len[1]));
        client.read_exact(&mut got_user).await?;
        let mut got_password = field(usize::from(client.read_u8().await?));
        client.read_exact(&mut got_password).await?;
        let ok = got_user == user.as_bytes() && got_password == password.as_bytes();
        client.write_all(&[1, u8::from(!ok)]).await?;
        if !ok {
            return Ok(());
        }
    }

    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    let host = match request[3] {
        1 => {
            let mut ip = [0; 4];
            client.read_exact(&mut ip).await?;
            Ipv4Addr::from(ip).to_string()
        }
        4 => {
            let mut ip = [0; 16];
            client.read_exact(&mut ip).await?;
            format!("[{}]", Ipv6Addr::from(ip))
        }
        3 => {
            let mut name = vec![0; usize::from(client.read_u8().await?)];
            client.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        _ => return Ok(()),
    };
    let destination = format!("{host}:{}", client.read_u16().await?);
    connects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(destination.clone());
    let reply = |code: u8| [5, code, 0, 1, 127, 0, 0, 1, 0, 0];
    if let Some(code) = config.refuse {
        return client.write_all(&reply(code)).await;
    }
    let Some(&to) = config.routes.get(&destination) else {
        return client.write_all(&reply(4)).await;
    };
    let Ok(mut provider) = TcpStream::connect(to).await else {
        return client.write_all(&reply(5)).await;
    };
    let mut first = vec![0; 4096];
    let said = tokio::time::timeout(GREETING_WAIT, provider.read(&mut first))
        .await
        .unwrap_or(Ok(0))?;
    let mut out = reply(0).to_vec();
    out.extend_from_slice(&first[..said]);
    client.write_all(&out).await?;
    tokio::io::copy_bidirectional(&mut client, &mut provider).await?;
    Ok(())
}
