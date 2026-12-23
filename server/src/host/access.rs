// SPDX-License-Identifier: MPL-2.0

//! Who may open which VM's console: accounts in the server's configuration, each with its
//! password and the VMs it may open, whatever runs the VMs. A VM that no account names is
//! open to none. The passwords are kept as Argon2id hashes, never in clear:
//! `qemu-dbus-webrtc hash-password` makes them, from passwords long and uncommon enough
//! (`acceptable`). Failed sign-ins slow a user down, then disable it (`Throttle`).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, Salt, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use tokio::sync::oneshot;

/// The VMs an account may open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// Every VM of the host ("*").
    All,
    /// These VMs, each by its UUID or its name.
    Only(Vec<String>),
}

impl Grant {
    /// The VMs as the configuration lists them: "*" alone for all of them.
    pub fn new(vms: Vec<String>) -> Result<Self> {
        if vms.is_empty() {
            bail!("no VM: list the VMs by UUID or name, or \"*\" for all of them");
        }
        if vms.iter().any(|vm| vm == "*") {
            if vms.len() > 1 {
                bail!("\"*\" stands for all the VMs: alone in the list");
            }
            return Ok(Self::All);
        }
        if vms.iter().any(|vm| vm.trim().is_empty()) {
            bail!("an empty VM name");
        }
        Ok(Self::Only(vms))
    }
}

/// The longest user name, in bytes: a sign-in with a longer one is refused unseen, as the names
/// that fail are remembered (`Throttle`).
pub const MAX_USER: usize = 255;

/// A user, its password's Argon2id hash in the PHC format, the VMs it may open, and whether it
/// may ask their power actions.
#[derive(Debug, Clone)]
pub struct Account {
    pub user: String,
    hash: String,
    pub grant: Grant,
    /// It may reset the VMs it opens, from the console. Not unless said.
    pub power: bool,
    /// It may watch the sessions of the VMs it opens, and ask to control them, with the consent
    /// of the user signed in to the guest. Not unless said.
    pub shadow: bool,
}

impl Account {
    /// The account as the configuration gives it: checked now, so that a wrong hash fails the
    /// start rather than every login.
    pub fn new(user: String, hash: String, grant: Grant) -> Result<Self> {
        if user.is_empty() {
            bail!("an empty user");
        }
        if user.len() > MAX_USER {
            bail!("a user of {} bytes: {MAX_USER} at most", user.len());
        }
        if !checkable(&hash) {
            bail!(
                "the password of {user} is not an Argon2 hash: make one with \
                 `qemu-dbus-webrtc hash-password`"
            );
        }
        Ok(Self {
            user,
            hash,
            grant,
            power: false,
            shadow: false,
        })
    }
}

/// Whether a password can be checked against `hash`: an Argon2 one with a whole salt, its result and
/// parameters Argon2 takes. Another algorithm's, or a truncated one, would refuse every password.
fn checkable(hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|hash| {
        Algorithm::try_from(hash.algorithm).is_ok()
            && hash
                .version
                .is_none_or(|version| Version::try_from(version).is_ok())
            && Params::try_from(&hash).is_ok()
            && hash.salt.is_some_and(|salt| {
                salt.decode_b64(&mut [0; Salt::MAX_LENGTH])
                    .is_ok_and(|salt| salt.len() >= argon2::MIN_SALT_LEN)
            })
            && hash.hash.is_some()
    })
}

/// The server's accounts.
#[derive(Debug, Clone)]
pub struct Accounts {
    accounts: Vec<Account>,
    /// What an unknown user's password is checked against: a hash of nothing anyone knows, so
    /// that a login takes as long whether the user exists or not.
    unknown: String,
    /// The users' failed sign-ins, shared by the clones the checks run with.
    throttle: Arc<Mutex<Throttle>>,
    /// How long a signed-in session lasts before its user signs in again.
    pub session_lifetime: Duration,
}

/// A session's lifetime unless the configuration says otherwise: a working day. ANSSI's
/// authentication guide (R12) asks for a limit adapted to the use; NIST SP 800-63B (2.1.3) for
/// one, at most 30 days at AAL1.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(12 * 3600);

impl Accounts {
    /// At least one account, each user once.
    pub fn new(accounts: Vec<Account>) -> Result<Self> {
        if accounts.is_empty() {
            bail!("no account");
        }
        for (i, account) in accounts.iter().enumerate() {
            if accounts[..i].iter().any(|a| a.user == account.user) {
                bail!("the user {} has two accounts", account.user);
            }
        }
        let unknown = hash(SaltString::generate(&mut OsRng).as_ref())?;
        Ok(Self {
            accounts,
            unknown,
            throttle: Arc::default(),
            session_lifetime: SESSION_LIFETIME,
        })
    }

    /// The account of `user`, once signed in: its rights as the configuration gives them now.
    pub fn account(&self, user: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.user == user)
    }

    /// The account of `user`, if `password` is its. Slow on purpose (Argon2): call it off the
    /// async threads. One password is checked whatever the user, an unknown user's against a
    /// hash of nothing, and the users are compared in constant time: the time tells neither
    /// which users exist nor how much of a name matched.
    ///
    /// A user that failed too often is refused without a check, as a wrong password is, until
    /// its delay is over (`Throttle`).
    pub fn check(&self, user: &str, password: &str) -> Option<&Account> {
        self.check_at(user, password, Instant::now())
    }

    fn check_at(&self, user: &str, password: &str, now: Instant) -> Option<&Account> {
        let throttle = || self.throttle.lock().unwrap_or_else(|e| e.into_inner());
        if !throttle().allowed(user, now) {
            // For the administrator only: the client gets a wrong password's answer.
            tracing::info!(
                user,
                "sign-in refused without a check: the user waits, or is disabled"
            );
            return None;
        }
        let found = self.verify(user, password);
        if found.is_some() {
            throttle().succeeded(user);
        } else {
            throttle().failed(user, self.account(user).is_some(), now);
        }
        found
    }

    fn verify(&self, user: &str, password: &str) -> Option<&Account> {
        let mut found = None;
        for account in &self.accounts {
            let same: bool =
                subtle::ConstantTimeEq::ct_eq(user.as_bytes(), account.user.as_bytes()).into();
            if same {
                found = Some(account);
            }
        }
        let hash = found.map_or(self.unknown.as_str(), |account| account.hash.as_str());
        let password_ok = PasswordHash::new(hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        });
        found.filter(|_| password_ok)
    }
}

/// How many consecutive failures a user has before it waits between attempts.
const FREE_FAILURES: u32 = 5;
/// The wait after the first failure past those, doubled at each failure after it...
const FIRST_WAIT: Duration = Duration::from_secs(30);
/// ... up to this. NIST SP 800-63B 3.2.2 gives "30 seconds up to an hour" as an example.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);
/// Consecutive failures that disable the user until the server restarts: NIST SP 800-63B
/// 3.2.2's limit, "no more than 100".
const DISABLE_AFTER: u32 = 100;
/// The users followed at most: names nobody has are counted too (an unknown user is refused
/// as a known one is). Past this many, the oldest name without an account is forgotten; an
/// account's failures never are, or made-up names would give its user more attempts.
const FOLLOWED: usize = 10_000;

/// Consecutive failed sign-ins, by user name (ANSSI's authentication guide R10, NIST SP
/// 800-63B 3.2.2). Past `FREE_FAILURES` the user waits between attempts, longer at each
/// failure; at `DISABLE_AFTER` it is disabled until the server restarts. A success starts over.
/// An attempt refused for its wait is not a failure: waiting it out is what a user does.
#[derive(Debug, Default)]
struct Throttle {
    users: HashMap<String, Failures>,
}

#[derive(Debug, Clone, Copy)]
struct Failures {
    count: u32,
    last: Instant,
    /// The user has an account: these are kept.
    account: bool,
}

impl Throttle {
    /// Whether `user` may try now.
    fn allowed(&self, user: &str, now: Instant) -> bool {
        let Some(failures) = self.users.get(user) else {
            return true;
        };
        if failures.count >= DISABLE_AFTER {
            return false;
        }
        now >= failures.last + wait(failures.count)
    }

    /// `user`, which has an `account` or not, failed.
    fn failed(&mut self, user: &str, account: bool, now: Instant) {
        if !self.users.contains_key(user) && self.users.len() >= FOLLOWED {
            let oldest = self
                .users
                .iter()
                .filter(|(_, f)| !f.account)
                .min_by_key(|(_, f)| f.last)
                .map(|(u, _)| u.clone());
            if let Some(oldest) = oldest {
                self.users.remove(&oldest);
            }
        }
        let failures = self.users.entry(user.to_owned()).or_insert(Failures {
            count: 0,
            last: now,
            account,
        });
        failures.count = failures.count.saturating_add(1);
        failures.last = now;
        if failures.count == DISABLE_AFTER {
            tracing::warn!(
                user,
                failures = failures.count,
                "user disabled until the server restarts: too many failed sign-ins"
            );
        } else if failures.count >= FREE_FAILURES {
            tracing::info!(
                user,
                failures = failures.count,
                wait_seconds = wait(failures.count).as_secs(),
                "failed sign-ins: the user waits before trying again"
            );
        }
    }

    fn succeeded(&mut self, user: &str) {
        self.users.remove(user);
    }
}

/// How long a user with `count` consecutive failures waits before its next attempt.
fn wait(count: u32) -> Duration {
    if count < FREE_FAILURES {
        return Duration::ZERO;
    }
    let doublings = (count - FREE_FAILURES).min(16);
    FIRST_WAIT.saturating_mul(1 << doublings).min(LONGEST_WAIT)
}

/// The shortest password `hash-password` takes, in characters (Unicode code points): NIST SP
/// 800-63B 3.1.1.2 asks for 15 for a password used alone; ANSSI's authentication guide (R21)
/// for at least 15 at its "strong" level.
pub const MIN_PASSWORD_LENGTH: usize = 15;

/// Whether `password` may be an account's: at least `MIN_PASSWORD_LENGTH` characters, and not
/// a common, leaked or predictable one (ANSSI's authentication guide R27, NIST SP 800-63B
/// 3.1.1.2's blocklist), as zxcvbn estimates: its lists of leaked passwords and common words,
/// and its patterns (repeats, sequences, keyboard rows, dates). No composition rule, no
/// maximum length. The error says why, as NIST asks.
pub fn acceptable(password: &str) -> Result<()> {
    let length = password.chars().count();
    if length < MIN_PASSWORD_LENGTH {
        bail!("{length} characters: a password takes at least {MIN_PASSWORD_LENGTH}");
    }
    let estimate = zxcvbn::zxcvbn(password, &["qemu-dbus-webrtc", "qemu", "webrtc"]);
    if estimate.score() < zxcvbn::Score::Three {
        let why = estimate
            .feedback()
            .and_then(|f| f.warning().map(|w| w.to_string()))
            .unwrap_or_else(|| "too easy to guess".to_owned());
        bail!("this password is too easy to guess: {why}");
    }
    Ok(())
}

/// A password's Argon2id hash, with a random salt, in the PHC format.
pub fn hash(password: &str) -> Result<String> {
    if password.is_empty() {
        bail!("an empty password");
    }
    let salt = SaltString::generate(&mut OsRng);
    // RFC 9106 section 4, the second recommended option, for when 2 GiB per hash is too much:
    // Argon2id, t=3 iterations, p=4 lanes, m=2^16 KiB (64 MiB). Checking a password takes the
    // parameters from its hash: hashes made with others still check.
    let params = Params::new(64 * 1024, 3, 4, None)
        .map_err(|e| anyhow::anyhow!("the Argon2 parameters: {e}"))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("hashing the password: {e}"))?
        .to_string())
}

/// How many password checks run at once: each takes 64 MiB and a CPU for a while (Argon2).
const CHECKS_AT_ONCE: usize = 2;
/// The sign-ins that wait for their check, at most. Past this, one gives way: the last of the
/// source that has the most, or the new one.
const MAX_WAITING: usize = 64;

/// The turns to check a password: a few at once, and a bounded queue. The turns go round the
/// sources (`source`), so that a flood from one holds up its own sign-ins, not the others'.
/// Behind a reverse proxy, all the clients are one source.
#[derive(Debug, Default)]
pub struct Checks {
    queue: Mutex<Queue>,
}

#[derive(Debug, Default)]
struct Queue {
    running: usize,
    /// The sources with sign-ins that wait, the next to have a turn first, and their sign-ins,
    /// in order: never an empty list.
    sources: VecDeque<(IpAddr, VecDeque<oneshot::Sender<Turn>>)>,
}

/// A turn to check a password: the next sign-in has it when this is dropped.
#[derive(Debug)]
pub struct Turn {
    checks: Arc<Checks>,
}

impl Checks {
    /// A turn for a sign-in from `peer`, once it comes; none when too many wait.
    pub async fn turn(self: &Arc<Self>, peer: IpAddr) -> Option<Turn> {
        let turn = {
            let mut queue = self.lock();
            if queue.running < CHECKS_AT_ONCE {
                queue.running += 1;
                return Some(Turn {
                    checks: self.clone(),
                });
            }
            queue.wait(source(peer))?
        };
        // An error: it gave way to another.
        turn.await.ok()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many checks run.
    #[cfg(test)]
    pub fn running(&self) -> usize {
        self.lock().running
    }
}

impl Queue {
    /// A place for a sign-in from `source`: none when too many wait, unless another source has
    /// more of them, by two at least (one less for it leaves it no worse off than this one).
    fn wait(&mut self, source: IpAddr) -> Option<oneshot::Receiver<Turn>> {
        // Those dropped while they waited.
        for (_, waiting) in &mut self.sources {
            waiting.retain(|turn| !turn.is_closed());
        }
        self.sources.retain(|(_, waiting)| !waiting.is_empty());
        let own = self.sources.iter().position(|(s, _)| *s == source);
        if self.sources.iter().map(|(_, w)| w.len()).sum::<usize>() >= MAX_WAITING {
            let own = own.map_or(0, |i| self.sources[i].1.len());
            let (_, most) = self.sources.iter_mut().max_by_key(|(_, w)| w.len())?;
            if most.len() < own + 2 {
                return None;
            }
            most.pop_back();
        }
        let (turn, given) = oneshot::channel();
        match own {
            Some(i) => self.sources[i].1.push_back(turn),
            None => self.sources.push_back((source, VecDeque::from([turn]))),
        }
        Some(given)
    }

    /// The next sign-in to have a turn: the first of the next source, which goes last.
    fn next(&mut self) -> Option<oneshot::Sender<Turn>> {
        let (source, mut waiting) = self.sources.pop_front()?;
        let next = waiting.pop_front();
        if !waiting.is_empty() {
            self.sources.push_back((source, waiting));
        }
        next
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        loop {
            let next = {
                let mut queue = self.checks.lock();
                let next = queue.next();
                if next.is_none() {
                    queue.running -= 1;
                }
                next
            };
            // Given with the queue unlocked: a turn no one takes is dropped, and passes on.
            match next {
                None => return,
                Some(next) if next.is_closed() => continue,
                Some(next) => {
                    let _ = next.send(Turn {
                        checks: self.checks.clone(),
                    });
                    return;
                }
            }
        }
    }
}

/// Whom an address counts for: itself, or in IPv6 its /48, the most one site has (RFC 6177).
pub fn source(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> 80 << 80).into(),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn account(user: &str, password: &str, vms: &[&str]) -> Account {
        let grant = Grant::new(vms.iter().map(|v| v.to_string()).collect()).unwrap();
        Account::new(user.into(), hash(password).unwrap(), grant).unwrap()
    }

    #[test]
    fn passwords_are_checked() {
        let accounts = Accounts::new(vec![
            account("alice", "secret", &["win11-alice"]),
            account("admin", "root", &["*"]),
        ])
        .unwrap();
        // RFC 9106's parameters, in the hash.
        assert!(
            accounts.accounts[0]
                .hash
                .starts_with("$argon2id$v=19$m=65536,t=3,p=4$")
        );
        assert_eq!(accounts.check("alice", "secret").unwrap().user, "alice");
        assert_eq!(accounts.check("admin", "root").unwrap().grant, Grant::All);
        assert!(accounts.check("alice", "root").is_none());
        assert!(accounts.check("admin", "secret").is_none());
        assert!(accounts.check("bob", "secret").is_none());
        assert!(accounts.check("", "").is_none());
        assert!(accounts.check("alic", "secret").is_none());
    }

    #[test]
    fn accounts_are_checked_at_start() {
        let grant = || Grant::All;
        assert!(Account::new("alice".into(), "secret".into(), grant()).is_err());
        // Another algorithm's hash, one cut before its result, parameters Argon2 refuses.
        let good = hash("secret").unwrap();
        let cut = &good[..good.rfind('$').unwrap()];
        for bad in [
            "$pbkdf2-sha256$i=600000,l=32$c2FsdHNhbHQ$Zm9vYmFyZm9vYmFyZm9vYmFy",
            cut,
            &good.replace("m=65536", "m=1"),
            // A salt of 4 bytes, and one that is not in base64.
            "$argon2id$v=19$m=64,t=1,p=1$c2FsdA$Zm9vYmFyZm9vYmFyZm9vYmFy",
            "$argon2id$v=19$m=64,t=1,p=1$salt.with-dots$Zm9vYmFyZm9vYmFyZm9vYmFy",
        ] {
            assert!(
                Account::new("alice".into(), bad.into(), grant()).is_err(),
                "{bad}"
            );
        }
        // Argon2's other variants, and a hash without its version.
        for algorithm in [Algorithm::Argon2i, Algorithm::Argon2d] {
            let params = Params::new(64, 1, 1, None).unwrap();
            let hash = Argon2::new(algorithm, Version::V0x13, params)
                .hash_password(b"secret", &SaltString::generate(&mut OsRng))
                .unwrap()
                .to_string();
            for hash in [hash.replace("$v=19", ""), hash] {
                let account = Account::new("alice".into(), hash, grant()).unwrap();
                let accounts = Accounts::new(vec![account]).unwrap();
                assert!(accounts.check("alice", "secret").is_some());
            }
        }
        assert!(Account::new(String::new(), hash("secret").unwrap(), grant()).is_err());
        let named = |length| Account::new("a".repeat(length), hash("secret").unwrap(), grant());
        assert!(named(MAX_USER).is_ok());
        assert!(named(MAX_USER + 1).is_err());
        assert!(Accounts::new(Vec::new()).is_err());
        let twice = vec![account("alice", "a", &["*"]), account("alice", "b", &["x"])];
        assert!(Accounts::new(twice).is_err());
    }

    #[test]
    fn grants() {
        let list = |vms: &[&str]| Grant::new(vms.iter().map(|v| v.to_string()).collect());
        assert_eq!(list(&["*"]).unwrap(), Grant::All);
        assert_eq!(
            list(&["win11", "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75"]).unwrap(),
            Grant::Only(vec![
                "win11".into(),
                "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75".into()
            ])
        );
        assert!(list(&[]).is_err());
        assert!(list(&["*", "win11"]).is_err());
        assert!(list(&["win11", " "]).is_err());
    }

    /// Made-up names do not have an account's failures forgotten, however many failures each
    /// has, and however they alternate with the account's.
    #[test]
    fn a_flood_of_names_forgets_no_failures() {
        let mut throttle = Throttle::default();
        let start = Instant::now();
        for i in 0..2 * FOLLOWED {
            throttle.failed(&format!("nobody{}", i % FOLLOWED), false, start);
        }
        for i in 0..FREE_FAILURES {
            assert!(throttle.allowed("alice", start));
            throttle.failed("alice", true, start);
            throttle.failed(&format!("other{i}"), false, start);
        }
        assert!(!throttle.allowed("alice", start));
        assert!(throttle.users.len() <= FOLLOWED + 1);
    }

    #[test]
    fn failures_slow_then_disable_a_user() {
        let accounts = Accounts::new(vec![account("alice", "secret", &["*"])]).unwrap();
        let start = Instant::now();
        let mut now = start;
        // The free failures, then a wait that doubles from 30 s.
        for _ in 0..FREE_FAILURES {
            assert!(accounts.check_at("alice", "wrong", now).is_none());
        }
        assert!(
            accounts.check_at("alice", "secret", now).is_none(),
            "refused while waiting"
        );
        now += Duration::from_secs(29);
        assert!(accounts.check_at("alice", "secret", now).is_none());
        now += Duration::from_secs(1);
        assert!(
            accounts.check_at("alice", "secret", now).is_some(),
            "the wait is over"
        );
        // A success starts over.
        assert!(accounts.check_at("alice", "secret", now).is_some());

        // Up to the limit: disabled, even with its password, however long it waits.
        for _ in 0..DISABLE_AFTER {
            now += LONGEST_WAIT;
            assert!(accounts.check_at("alice", "wrong", now).is_none());
        }
        now += LONGEST_WAIT * 10;
        assert!(accounts.check_at("alice", "secret", now).is_none());
        // Unknown users are counted alike.
        for _ in 0..FREE_FAILURES {
            assert!(accounts.check_at("bob", "x", start).is_none());
        }
        assert!(!accounts.throttle.lock().unwrap().allowed("bob", start));
    }

    fn address(i: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, i])
    }

    /// `count` sign-ins from `peer` that wait, each to give its name when it has its turn, and
    /// ends at once; or "refused".
    async fn sign_ins(
        checks: &Arc<Checks>,
        peer: IpAddr,
        name: &'static str,
        count: usize,
        told: &mpsc::UnboundedSender<String>,
    ) {
        for _ in 0..count {
            let (checks, told) = (checks.clone(), told.clone());
            tokio::spawn(async move {
                let turn = checks.turn(peer).await;
                let _ = told.send(match turn {
                    Some(_) => name.to_owned(),
                    None => format!("{name} refused"),
                });
            });
            tokio::task::yield_now().await;
        }
    }

    async fn all_turns(checks: &Arc<Checks>) -> Vec<Turn> {
        let mut turns = Vec::new();
        for _ in 0..CHECKS_AT_ONCE {
            turns.push(checks.turn(address(250)).await.unwrap());
        }
        turns
    }

    /// A flood from one address is bounded, and does not hold up another's sign-in: it has a
    /// place though the queue is full, and its turn comes among the first.
    #[tokio::test]
    async fn a_flood_holds_up_its_own_sign_ins() {
        let checks = Arc::new(Checks::default());
        let turns = all_turns(&checks).await;
        let (told_tx, mut told) = mpsc::unbounded_channel();
        sign_ins(&checks, address(1), "flood", MAX_WAITING + 10, &told_tx).await;
        for _ in 0..10 {
            assert_eq!(told.recv().await.unwrap(), "flood refused");
        }
        sign_ins(&checks, address(2), "user", 1, &told_tx).await;
        assert_eq!(told.recv().await.unwrap(), "flood refused", "gives way");
        assert!(told.try_recv().is_err());
        assert_eq!(checks.running(), CHECKS_AT_ONCE);
        drop(turns);
        drop(told_tx);
        let mut order = Vec::new();
        while let Some(name) = told.recv().await {
            order.push(name);
        }
        assert_eq!(order.len(), MAX_WAITING);
        let user = order.iter().position(|name| name == "user").unwrap();
        assert!(user <= CHECKS_AT_ONCE, "turn {user}");
        assert_eq!(checks.running(), 0);
        assert!(checks.lock().sources.is_empty());
    }

    /// Sources with as many sign-ins each keep them: a new one does not drive out another.
    #[tokio::test]
    async fn no_sign_in_drives_out_its_equal() {
        let checks = Arc::new(Checks::default());
        let turns = all_turns(&checks).await;
        let (told_tx, mut told) = mpsc::unbounded_channel();
        for i in 0..MAX_WAITING as u8 {
            sign_ins(&checks, address(i), "first", 1, &told_tx).await;
        }
        sign_ins(&checks, address(200), "late", 1, &told_tx).await;
        assert_eq!(told.recv().await.unwrap(), "late refused");
        assert!(told.try_recv().is_err());
        drop(turns);
    }

    /// A sign-in dropped while it waits, or as its turn comes, leaves the turn to the next.
    #[tokio::test]
    async fn a_dropped_sign_in_passes_its_turn() {
        let checks = Arc::new(Checks::default());
        let turns = all_turns(&checks).await;
        let mut waiting: Vec<_> = (0..3).map(|_| Box::pin(checks.turn(address(1)))).collect();
        for turn in &mut waiting {
            assert!(futures_util::poll!(turn).is_pending());
        }
        let last = waiting.pop().unwrap();
        // One dropped before, one once its turn was given.
        drop(waiting.remove(0));
        drop(turns);
        drop(waiting);
        assert!(last.await.is_some());
        assert_eq!(checks.running(), 0);
    }

    #[test]
    fn whom_an_address_counts_for() {
        let of = |address: &str| source(address.parse().unwrap()).to_string();
        assert_eq!(of("192.0.2.7"), "192.0.2.7");
        assert_eq!(of("::ffff:192.0.2.7"), "192.0.2.7");
        assert_eq!(of("2001:db8:1:2:3:4:5:6"), "2001:db8:1::");
    }

    #[test]
    fn waits() {
        assert_eq!(wait(FREE_FAILURES - 1), Duration::ZERO);
        assert_eq!(wait(FREE_FAILURES), Duration::from_secs(30));
        assert_eq!(wait(FREE_FAILURES + 1), Duration::from_secs(60));
        assert_eq!(wait(FREE_FAILURES + 7), LONGEST_WAIT);
        assert_eq!(wait(DISABLE_AFTER), LONGEST_WAIT);
    }

    #[test]
    fn the_followed_users_are_bounded() {
        let mut throttle = Throttle::default();
        let now = Instant::now();
        for i in 0..FOLLOWED + 10 {
            throttle.failed(
                &format!("user{i}"),
                false,
                now + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(throttle.users.len(), FOLLOWED);
        assert!(
            !throttle.users.contains_key("user0"),
            "the oldest is forgotten"
        );
    }

    #[test]
    fn passwords_must_be_long_and_uncommon() {
        assert!(acceptable("short").is_err());
        assert!(
            acceptable("éééééééééééééé").is_err(),
            "14 characters, not bytes"
        );
        assert!(acceptable("passwordpassword").is_err());
        assert!(acceptable("aaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(acceptable("123456789012345678").is_err());
        assert!(acceptable("qemu-dbus-webrtc1").is_err());
        assert!(acceptable("correct horse battery staple").is_ok());
        assert!(acceptable("Vj7#qL9!mZ2@wX5$").is_ok());
    }

    #[test]
    fn older_hashes_still_check() {
        let older = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$"; // salt "somesalt"
        let older = format!(
            "{older}{}",
            Argon2::default()
                .hash_password(b"secret", &SaltString::from_b64("c29tZXNhbHQ").unwrap())
                .unwrap()
                .hash
                .unwrap()
        );
        let accounts = Accounts::new(vec![
            Account::new("alice".into(), older, Grant::All).unwrap(),
        ])
        .unwrap();
        assert!(accounts.check("alice", "secret").is_some());
    }
}
