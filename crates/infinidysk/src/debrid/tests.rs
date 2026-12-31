//! The accounts at run time, against the simulated services.

use std::io::Write;
use std::sync::{Mutex as StdMutex, PoisonError};

use infinidysk_core::JobId;
use infinidysk_db::torrents::{NewTorrentJob, TorrentOrigin, TorrentSubmission};
use infinidysk_debrid::{FileRef, Lookup, RangeReader, ReadMode, RemoteState};
use infinidysk_testkit::debrid::{ApiFault, Call, FakeDebrid, Options, Pack, Stage, When};
use tokio::io::AsyncReadExt as _;

use super::api::{DebridAccountView, DebridState};
use super::*;
use crate::config::{DebridService, Secret, TorrentClient};

const MAIN: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

/// Both services, a database and what was logged on this thread.
struct Rig {
    torbox: FakeDebrid,
    real_debrid: FakeDebrid,
    db: Db,
    path: std::path::PathBuf,
    log: Log,
    _logging: tracing::subscriber::DefaultGuard,
}

#[derive(Clone, Default)]
struct Log(Arc<StdMutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn count(&self, text: &str) -> usize {
        let log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&log).matches(text).count()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for end in ["", "-wal", "-shm"] {
            let mut path = self.path.clone().into_os_string();
            path.push(end);
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Rig {
    async fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("infinidysk-debrid-{}.sqlite", Uuid::now_v7()));
        let log = Log::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer({
                let log = log.clone();
                move || log.clone()
            })
            .finish();
        Self {
            torbox: FakeDebrid::torbox().await.unwrap(),
            real_debrid: FakeDebrid::start(Options {
                user_id: 7,
                ..Options::real_debrid()
            })
            .await
            .unwrap(),
            db: Db::connect(&format!("sqlite:{}", path.display()))
                .await
                .unwrap(),
            path,
            log,
            _logging: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Starts the accounts as the process does, with the loop that looks after them.
    async fn start(&self, settings: &Settings, variables: bool) -> Running {
        let vars = [(
            SIMULATOR.to_owned(),
            format!(
                "torbox={}, real_debrid={}",
                self.torbox.url(),
                self.real_debrid.url()
            ),
        )];
        let debrid = Debrid::start(
            self.db.clone(),
            settings,
            variables,
            endpoints(&vars).unwrap(),
        )
        .await
        .unwrap();
        let debrid = Arc::new(debrid);
        let task = tokio::spawn(Arc::clone(&debrid).run());
        Running { debrid, task }
    }

    fn token(&self) -> String {
        self.torbox.token()
    }

    async fn row(&self, id: Uuid) -> DebridAccount {
        self.db.debrid_account(id).await.unwrap().unwrap()
    }
}

struct Running {
    debrid: Arc<Debrid>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    /// Saves as the settings route does.
    async fn save(
        &self,
        settings: &mut Settings,
        change: impl FnOnce(&mut Settings),
    ) -> Result<(), String> {
        let mut wanted = settings.clone();
        change(&mut wanted);
        let confirmed = self
            .debrid
            .confirm(settings, &mut wanted)
            .await
            .map_err(|refusal| refusal.to_string())?;
        self.debrid.apply(&wanted, confirmed).await;
        *settings = wanted;
        Ok(())
    }

    async fn view(&self, id: Uuid) -> DebridAccountView {
        let views = self.debrid.view().await.unwrap();
        views.into_iter().find(|v| v.id == id).unwrap()
    }

    /// Waits until the account serves, or stops for `why`.
    async fn until(&self, id: Uuid, why: Option<Suspension>) {
        let mut standing = self.debrid.standing();
        let reached = standing.wait_for(|s| s.get(&id) == Some(&why));
        timeout(Duration::from_secs(10), reached)
            .await
            .unwrap_or_else(|_| panic!("the account never reached {why:?}"))
            .unwrap();
    }

    /// Waits until the last look at the account ended as `done` wants it.
    async fn viewed(&self, id: Uuid, done: impl Fn(&DebridAccountView) -> bool) {
        for _ in 0..500 {
            if done(&self.view(id).await) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the account never got there: {:?}", self.view(id).await);
    }

    fn account(&self, id: Uuid) -> Account {
        self.debrid.accounts().get(id).unwrap()
    }

    /// Opens the first file of a finished pack in the account and reads its first byte.
    async fn open(&self, fake: &FakeDebrid, id: Uuid) -> RangeReader {
        let pack = Pack::single("placeholder-pack.mkv", 3_000_000);
        let item = fake.users_item(&pack, Stage::Ready);
        let account = self.account(id);
        let Lookup::Found(remote) = account.remote(&item.into()).await.unwrap() else {
            panic!("the item is gone");
        };
        assert_eq!(remote.state, RemoteState::Complete);
        let file = FileRef::new(&remote, &remote.files[0]);
        let mut reader = account.open(file, ReadMode::Probe, None).unwrap();
        reader.read_u8().await.unwrap();
        reader
    }
}

fn account(id: Uuid, service: DebridService, token: &str) -> config::DebridAccount {
    config::DebridAccount {
        id,
        name: format!("account {}", id.as_u128()),
        service,
        token: Secret(token.to_owned()),
        enabled: true,
    }
}

fn settings(accounts: Vec<config::DebridAccount>) -> Settings {
    Settings {
        debrid: config::Debrid { accounts },
        ..Settings::default()
    }
}

/// Lets `by` pass on our clock at once. Sockets and the database work in real time.
async fn skip(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

async fn ended(mut reader: RangeReader) -> Error {
    let mut rest = Vec::new();
    let error = reader.read_to_end(&mut rest).await.unwrap_err();
    Error::of(&error).unwrap().clone()
}

/// A saved account and the settings that hold it.
async fn with_account(rig: &Rig) -> (Running, Settings) {
    let mut settings = settings(Vec::new());
    let running = rig.start(&settings, false).await;
    running
        .save(&mut settings, |s| {
            s.debrid
                .accounts
                .push(account(MAIN, DebridService::TorBox, &rig.token()));
        })
        .await
        .unwrap();
    running.until(MAIN, None).await;
    (running, settings)
}

#[tokio::test]
async fn without_accounts_nothing_connects_or_wakes_up() {
    let rig = Rig::new().await;
    let running = rig.start(&Settings::default(), false).await;
    let standing = running.debrid.standing();
    tokio::time::sleep(Duration::from_millis(50)).await;
    skip(Duration::from_hours(48)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!standing.has_changed().unwrap());
    assert!(running.debrid.view().await.unwrap().is_empty());
    assert_eq!(running.debrid.due().await, (Vec::new(), None));
    assert!(rig.torbox.log().is_empty() && rig.real_debrid.log().is_empty());
    assert_eq!(rig.log.0.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn a_dead_service_delays_nothing_and_is_reported_once() {
    let rig = Rig::new().await;
    let (running, mut settings) = with_account(&rig).await;
    drop(running);

    rig.torbox.fault(Call::User, When::Always, ApiFault::Hang);
    let begun = std::time::Instant::now();
    let running = rig.start(&settings, false).await;
    // Its token was confirmed before, so it serves at once; the look goes on beside it.
    assert_eq!(running.account(MAIN).suspension(), None);
    running
        .save(&mut settings, |s| {
            s.performance.preset = Preset::MaxPlayback;
        })
        .await
        .unwrap();
    assert!(begun.elapsed() < Duration::from_secs(5));

    rig.torbox.clear_faults();
    rig.torbox
        .fault(Call::User, When::Always, ApiFault::Status(502));
    skip(ANSWER).await;
    running.viewed(MAIN, |v| v.unanswered.is_some()).await;
    for _ in 0..3 {
        let asked = rig.torbox.calls(Call::User);
        skip(UNANSWERED).await;
        while rig.torbox.calls(Call::User) == asked {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert_eq!(running.view(MAIN).await.state, DebridState::Ready);
    assert_eq!(rig.log.count("could not check a debrid account"), 1);
    rig.torbox.clear_faults();
    skip(UNANSWERED).await;
    running.viewed(MAIN, |v| v.unanswered.is_none()).await;
    assert_eq!(rig.log.count("the debrid service answers again"), 1);
}

#[tokio::test]
async fn a_revoked_token_suspends_until_the_same_user_answers() {
    let rig = Rig::new().await;
    let (running, settings) = with_account(&rig).await;
    let reader = running.open(&rig.torbox, MAIN).await;

    rig.torbox.revoke_token();
    let error = running.account(MAIN).page(None).await.unwrap_err();
    assert_eq!(error, Error::Unauthorized);
    assert_eq!(
        ended(reader).await,
        Error::Suspended(Suspension::Unauthorized)
    );
    running.until(MAIN, Some(Suspension::Unauthorized)).await;
    running
        .viewed(MAIN, |v| {
            v.state == DebridState::Unauthorized && v.reason.is_some()
        })
        .await;
    let row = rig.row(MAIN).await;
    assert_eq!(row.state, AccountState::Unauthorized);
    let ahead = row.retry_at.unwrap() - now_ms();
    assert!((3_500_000..=3_600_000).contains(&ahead), "{ahead}");
    drop(running);

    // The suspension holds from the first moment after a restart, before anyone asks.
    let running = rig.start(&settings, false).await;
    assert_eq!(
        running.account(MAIN).suspension(),
        Some(Suspension::Unauthorized)
    );
    // Looks that fail again change nothing and say nothing.
    for _ in 0..3 {
        let asked = rig.torbox.calls(Call::User);
        skip(SUSPENDED).await;
        while rig.torbox.calls(Call::User) == asked {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert_eq!(rig.log.count("a debrid account is suspended"), 1);

    // Another person's account behind the same token stays out.
    rig.torbox.log_in(&rig.token(), 2);
    assert_eq!(
        running.debrid.look(MAIN, true).await,
        Look::Suspended(OTHER_USER.to_owned())
    );
    rig.torbox.log_in(&rig.token(), 1);
    skip(SUSPENDED).await;
    running.until(MAIN, None).await;
    running
        .viewed(MAIN, |v| v.state == DebridState::Ready)
        .await;
    assert_eq!(rig.row(MAIN).await.state, AccountState::Ready);
    assert_eq!(rig.log.count("the debrid account works again"), 1);
    assert_eq!(rig.log.count("a debrid account is suspended"), 1);
    assert_eq!(rig.log.count(&rig.token()), 0);
}

/// Submits a job to the account and lets it wait for a day.
async fn waiting_job(db: &Db) -> JobId {
    let new = NewTorrentJob {
        id: JobId::new(),
        created_at: 1,
        origin: TorrentOrigin::Manual,
        client: None,
        arr_instance: None,
        info_hash: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        account: MAIN,
        downloads: false,
        category: "tv",
        name: "placeholder-pack",
        selection: None,
        total_bytes: 0,
        source: b"placeholder",
        change: None,
    };
    let TorrentSubmission::Created(job) = db.submit_torrent(&new).await.unwrap() else {
        panic!("the job is new");
    };
    delay(db, job.id).await;
    job.id
}

async fn delay(db: &Db, id: JobId) {
    let stamp = db.torrent_job(id).await.unwrap().unwrap().stamp();
    let until = now_ms() + 86_400_000;
    assert!(db.delay_torrent(&stamp, until, "waits", 2).await.unwrap());
}

async fn is_due(db: &Db, id: JobId) -> bool {
    let due = db.due_torrents(now_ms(), 10).await.unwrap();
    due.iter().any(|job| job.id == id)
}

#[tokio::test]
async fn jobs_go_on_once_a_new_token_or_a_reconnect_brings_the_account_back() {
    let rig = Rig::new().await;
    let (running, mut settings) = with_account(&rig).await;
    let job = waiting_job(&rig.db).await;
    assert_eq!(running.debrid.look(MAIN, false).await, Look::Serves);
    assert!(!is_due(&rig.db, job).await, "a routine look wakes nothing");
    assert_eq!(running.debrid.look(MAIN, true).await, Look::Serves);
    assert!(is_due(&rig.db, job).await);

    delay(&rig.db, job).await;
    rig.torbox.log_in("placeholder-new", 1);
    assert!(matches!(
        running.debrid.look(MAIN, false).await,
        Look::Suspended(_)
    ));
    assert!(!is_due(&rig.db, job).await);
    running
        .save(&mut settings, |s| {
            s.debrid.accounts[0].token = Secret("placeholder-new".to_owned());
        })
        .await
        .unwrap();
    assert_eq!(running.account(MAIN).suspension(), None);
    assert!(is_due(&rig.db, job).await);
    assert_eq!(rig.log.count("a debrid account is suspended"), 1);
    assert_eq!(rig.log.count("the debrid account works again"), 1);
}

#[tokio::test]
async fn an_ended_plan_suspends_until_it_is_renewed_or_someone_asks() {
    let rig = Rig::new().await;
    let (running, _) = with_account(&rig).await;
    rig.torbox.set_subscribed(false);
    // A look alone suspends nothing: reads may still work.
    assert_eq!(running.debrid.look(MAIN, false).await, Look::Serves);
    let list = async || running.account(MAIN).page(None).await.map(drop);
    assert!(matches!(list().await, Err(Error::Plan(_))));
    running.viewed(MAIN, |v| v.state == DebridState::Plan).await;
    assert_eq!(rig.row(MAIN).await.state, AccountState::Plan);
    assert!(matches!(
        running.debrid.look(MAIN, false).await,
        Look::Suspended(_)
    ));
    rig.torbox.set_subscribed(true);
    skip(SUSPENDED).await;
    running.until(MAIN, None).await;

    // A paid plan that is refused all the same is one outage, however often it returns.
    let suspended = rig.log.count("a debrid account is suspended");
    for _ in 0..3 {
        let refusal = ApiFault::error("PLAN_RESTRICTED_FEATURE");
        rig.torbox.fault(Call::List, When::Once, refusal);
        assert!(matches!(list().await, Err(Error::Plan(_))));
        running.until(MAIN, Some(Suspension::Plan)).await;
        running
            .viewed(MAIN, |v| v.state == DebridState::Plan && v.reason.is_some())
            .await;
        skip(Duration::from_mins(59)).await;
        assert_eq!(running.debrid.look(MAIN, false).await, Look::Serves);
    }
    assert_eq!(
        rig.log.count("a debrid account is suspended"),
        suspended + 1
    );
    let again = rig.log.count("the debrid account works again");
    skip(STEADY + Duration::from_secs(1)).await;
    for _ in 0..500 {
        if rig.log.count("the debrid account works again") > again {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nobody said that the account works again");
}

#[tokio::test]
async fn a_token_is_taken_only_for_the_user_the_account_belongs_to() {
    let rig = Rig::new().await;
    let (running, mut settings) = with_account(&rig).await;
    let old = rig.token();
    let retoken = |token: &'static str| {
        move |s: &mut Settings| s.debrid.accounts[0].token = Secret(token.to_owned())
    };

    rig.torbox.log_in("placeholder-second-user", 2);
    let refused = running
        .save(&mut settings, retoken("placeholder-second-user"))
        .await;
    assert_eq!(refused, Err(OTHER_USER.to_owned()));
    let refused = running
        .save(&mut settings, retoken("placeholder-wrong"))
        .await;
    assert_eq!(refused, Err("TorBox rejected this token.".to_owned()));
    rig.torbox
        .fault(Call::User, When::Once, ApiFault::Status(502));
    let refused = running
        .save(&mut settings, retoken("placeholder-new"))
        .await
        .unwrap_err();
    assert!(
        refused.starts_with("TorBox did not confirm this token, so it was not saved"),
        "{refused}"
    );
    assert_eq!(settings.debrid.accounts[0].token.0, old);
    assert_eq!(running.account(MAIN).suspension(), None);

    // The same user twice, in one save or in two.
    rig.torbox.log_in(&old, 1);
    let twice = running
        .save(&mut settings, |s| {
            s.debrid.accounts.push(account(
                OTHER,
                DebridService::TorBox,
                "placeholder-torbox-token",
            ));
        })
        .await;
    assert_eq!(twice, Err(IN_LIST.to_owned()));

    // A new token of the same user works at once, and ends what used the old one.
    let reader = running.open(&rig.torbox, MAIN).await;
    rig.torbox.log_in("placeholder-new", 1);
    running
        .save(&mut settings, retoken("placeholder-new"))
        .await
        .unwrap();
    assert_eq!(ended(reader).await, Error::Suspended(Suspension::Replaced));
    assert_eq!(running.account(MAIN).suspension(), None);
    running.open(&rig.torbox, MAIN).await;
}

#[tokio::test]
async fn a_user_who_returns_gets_the_earlier_id_back() {
    let rig = Rig::new().await;
    let (running, mut settings) = with_account(&rig).await;
    let reader = running.open(&rig.torbox, MAIN).await;
    running
        .save(&mut settings, |s| s.debrid.accounts.clear())
        .await
        .unwrap();
    assert_eq!(ended(reader).await, Error::Suspended(Suspension::Removed));
    assert!(running.debrid.accounts().get(MAIN).is_none());
    assert!(running.debrid.standing().borrow().is_empty());
    assert_eq!(rig.row(MAIN).await.state, AccountState::Disabled);

    running
        .save(&mut settings, |s| {
            s.debrid
                .accounts
                .push(account(OTHER, DebridService::TorBox, &rig.token()));
            s.torrents.clients.push(TorrentClient {
                id: Uuid::from_u128(9),
                name: "tv".to_owned(),
                username: "tv".to_owned(),
                password: Secret("placeholder-password".to_owned()),
                account: Some(OTHER),
                downloads: Some(true),
            });
        })
        .await
        .unwrap();
    assert_eq!(settings.debrid.accounts[0].id, MAIN);
    assert_eq!(settings.torrents.clients[0].account, Some(MAIN));
    assert_eq!(settings.torrents.clients[0].downloads, Some(true));
    assert_eq!(rig.row(MAIN).await.state, AccountState::Ready);
    running.open(&rig.torbox, MAIN).await;
}

#[tokio::test]
async fn switching_off_ends_readers_and_switching_on_asks_first() {
    let rig = Rig::new().await;
    let (running, mut settings) = with_account(&rig).await;
    running
        .save(&mut settings, |s| {
            s.debrid.accounts.push(account(
                OTHER,
                DebridService::RealDebrid,
                &rig.real_debrid.token(),
            ));
        })
        .await
        .unwrap();
    let mut other = running.open(&rig.real_debrid, OTHER).await;
    let reader = running.open(&rig.torbox, MAIN).await;
    running
        .save(&mut settings, |s| s.debrid.accounts[0].enabled = false)
        .await
        .unwrap();
    assert_eq!(ended(reader).await, Error::Suspended(Suspension::Disabled));
    assert_eq!(rig.row(MAIN).await.state, AccountState::Disabled);
    assert_eq!(running.view(MAIN).await.state, DebridState::Disabled);
    assert_eq!(running.debrid.look(MAIN, true).await, Look::Outdated);

    // Nothing serves before the service named the user again.
    rig.torbox
        .fault(Call::User, When::Once, ApiFault::Status(502));
    running
        .save(&mut settings, |s| s.debrid.accounts[0].enabled = true)
        .await
        .unwrap();
    running.viewed(MAIN, |v| v.unanswered.is_some()).await;
    assert_eq!(running.view(MAIN).await.state, DebridState::Checking);
    assert!(running.account(MAIN).suspension().is_some());
    skip(HELD).await;
    running.until(MAIN, None).await;
    running
        .viewed(MAIN, |v| v.state == DebridState::Ready)
        .await;

    // All of that left the other account's reader alone.
    let mut rest = Vec::new();
    other.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest.len(), 2_999_999);
}

#[tokio::test]
async fn a_token_from_a_variable_is_held_until_its_user_is_known() {
    let rig = Rig::new().await;
    let (running, settings) = with_account(&rig).await;
    drop(running);

    rig.torbox
        .fault(Call::User, When::Once, ApiFault::Status(502));
    let running = rig.start(&settings, true).await;
    assert!(running.account(MAIN).suspension().is_some());
    running.viewed(MAIN, |v| v.unanswered.is_some()).await;
    skip(HELD).await;
    running.until(MAIN, None).await;
    drop(running);

    rig.torbox.log_in(&rig.token(), 2);
    let running = rig.start(&settings, true).await;
    running.until(MAIN, Some(Suspension::Unauthorized)).await;
    running
        .viewed(MAIN, |v| v.reason.as_deref() == Some(OTHER_USER))
        .await;
}

#[test]
fn a_simulator_takes_local_addresses_only() {
    let check = |value: &str| endpoints(&[(SIMULATOR.to_owned(), value.to_owned())]);
    for local in [
        "127.0.0.1",
        "10.1.2.3",
        "192.168.1.2:4101",
        "[::1]",
        "[fd00::1]:4101",
    ] {
        let value = format!("torbox=http://{local},real_debrid=http://127.0.0.1:4102");
        assert!(check(&value).is_ok(), "{local}");
    }
    for bad in [
        "",
        "http://127.0.0.1:4101",
        "torbox=http://127.0.0.1:4101",
        "torbox=http://127.0.0.1:4101,other=http://127.0.0.1:4102",
        "torbox=http://1.1.1.1,real_debrid=http://127.0.0.1:4102",
        "torbox=http://169.254.169.254,real_debrid=http://127.0.0.1:4102",
        "torbox=http://[::ffff:1.1.1.1],real_debrid=http://127.0.0.1:4102",
        "torbox=http://localhost:4101,real_debrid=http://127.0.0.1:4102",
        "torbox=http://u:p@127.0.0.1,real_debrid=http://127.0.0.1:4102",
        "torbox=http://127.0.0.1/x,real_debrid=http://127.0.0.1:4102",
    ] {
        let error = check(bad).unwrap_err().to_string();
        assert!(error.starts_with(SIMULATOR), "{bad}: {error}");
        assert!(!error.contains("127.0.0.1"), "{error}");
    }
    assert!(endpoints(&[]).is_ok());
}
