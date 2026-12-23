// SPDX-License-Identifier: MPL-2.0

//! The users' sign-ins and sessions in the Linux audit trail, as sshd and login record theirs:
//! `USER_AUTH` for each password checked, `USER_ACCT` for an access refused, `USER_LOGIN` and
//! `USER_LOGOUT` around each session; and `USER_DEVICE` for each USB device a client attaches to
//! the VM, or takes back. auditd keeps them, `ausearch -m USER_LOGIN` finds them.
//!
//! The messages follow libaudit's `audit_log_acct_message` (linux-audit/audit-userspace,
//! lib/audit_logging.c): `op=… acct="…" exe="…" hostname=? addr=… terminal=? res=success|failed`,
//! a value with a quote, a space, a control or a non-ASCII byte written in hexadecimal instead,
//! unquoted. The server adds `vm`, the virtual machine's name, and `uuid`, its UUID, both
//! defined by the field dictionary (linux-audit/audit-documentation,
//! specs/fields/field-dictionary.csv), `?` when unknown; the kind of session is in `op`. The
//! kernel adds the process's identity. Sending them takes `CAP_AUDIT_WRITE`, and the host's user
//! namespace: from another (a container that has its own), the kernel refuses them.
//!
//! One thread holds the audit socket and sends the events in order, so that no session waits
//! for the kernel, which may hold a sender while its backlog is full. The queue is bounded: past
//! it, events are dropped, and the drop is logged. Each kind of failure is logged once, then at
//! debug level; the server goes on without its audit trail.

use std::collections::HashSet;
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::net::netlink::{self, SocketAddrNetlink};
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType};
use tracing::{debug, info, warn};

/// The message types (linux-audit/audit-documentation, specs/messages/message-dictionary.csv).
const USER_AUTH: u16 = 1100;
const USER_ACCT: u16 = 1101;
const USER_LOGIN: u16 = 1112;
const USER_LOGOUT: u16 = 1113;
const USER_DEVICE: u16 = 1137;

/// netlink(7): the header's flags, and the type of the kernel's answer.
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLMSG_ERROR: u16 = 0x2;
const HEADER: usize = 16;

/// The longest value kept, account or VM name: a client chooses the name it signs in with, and
/// the kernel takes messages of a few kilobytes at most. libaudit keeps 32 bytes of an account
/// (`UT_NAMESIZE`), too few for an identity provider's `<issuer>|<subject>`.
const MAX_VALUE: usize = 256;

/// How long the kernel has to answer an event: it answers within the send, so only an answer
/// lost on the way waits this long.
const ANSWER_TIME: Duration = Duration::from_millis(500);

/// The events waiting for the thread, at most.
const QUEUE: usize = 1024;

/// How long the server waits for the queue to empty before it exits.
const FLUSH_TIME: Duration = Duration::from_secs(2);

enum Request {
    Event(u16, String),
    /// Answered once the events before it are sent.
    Flush(mpsc::Sender<()>),
}

/// The audit thread's queue and the server's executable, once `init` ran.
struct Audit {
    queue: SyncSender<Request>,
    exe: String,
    /// The events dropped, the queue full, since the last ones were logged.
    dropped: AtomicU64,
}

static AUDIT: OnceLock<Option<Audit>> = OnceLock::new();

/// Open the audit socket and start the thread that sends the events. Without audit in the
/// kernel, the events go nowhere.
pub fn init() {
    AUDIT.get_or_init(|| {
        let socket = match rustix::net::socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(netlink::AUDIT),
        ) {
            Ok(socket) => socket,
            Err(e) => {
                info!(error = %e, "no audit trail: the kernel has no audit");
                return None;
            }
        };
        // Without it, a lost answer would hold the thread, and every later event, for ever.
        if let Err(e) = rustix::net::sockopt::set_socket_timeout(
            &socket,
            rustix::net::sockopt::Timeout::Recv,
            Some(ANSWER_TIME),
        ) {
            warn!(error = %e, "no audit trail: its socket takes no timeout");
            return None;
        }
        let (queue, requests) = mpsc::sync_channel(QUEUE);
        let spawned = std::thread::Builder::new()
            .name("audit".into())
            .spawn(move || run(&mut Netlink(socket), requests));
        if let Err(e) = spawned {
            warn!(error = %e, "no audit trail: its thread did not start");
            return None;
        }
        // Its bytes, as libaudit reads the link: a path need not be UTF-8.
        let exe = std::env::current_exe()
            .map(|path| std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec())
            .unwrap_or_else(|_| b"qemu-dbus-webrtc".to_vec());
        Some(Audit {
            queue,
            exe: encode(&exe),
            dropped: AtomicU64::new(0),
        })
    });
}

/// Wait until the events recorded so far are sent, `FLUSH_TIME` at most: before the server
/// exits, once its sessions are gone.
pub fn flush() {
    let Some(Some(audit)) = AUDIT.get() else {
        return;
    };
    let deadline = Instant::now() + FLUSH_TIME;
    let (done, sent) = mpsc::channel();
    let mut request = Request::Flush(done);
    // The queue full: room comes as the thread sends.
    loop {
        match audit.queue.try_send(request) {
            Ok(()) => break,
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                request = back;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return,
        }
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if sent.recv_timeout(left).is_err() {
        warn!("audit events not all recorded before the server exits");
    }
}

/// A password checked for the account `account`, from `addr`.
pub fn authenticated(account: &str, addr: Option<IpAddr>, ok: bool) {
    record(USER_AUTH, "password", account, &[], addr, ok);
}

/// A client, past its sign-in (if the server has accounts), on its way to a session on a VM:
/// what the audit trail says of it.
#[derive(Clone)]
pub struct Client {
    account: String,
    /// The VM's name, once known: the client's when it named the VM, QEMU's once attached.
    name: Option<String>,
    /// The VM's UUID, once known.
    uuid: Option<String>,
    addr: Option<IpAddr>,
}

impl Client {
    /// The account (empty without accounts).
    pub fn account(&self) -> &str {
        &self.account
    }

    /// The account `account` (empty without accounts), from `addr` when the server sees it,
    /// asking for the VM `vm`, a UUID or a name.
    pub fn new(account: &str, vm: &str, addr: Option<IpAddr>) -> Self {
        let uuid = crate::vms::normalize(vm);
        Self {
            account: account.to_owned(),
            name: uuid.is_none().then(|| vm.to_owned()),
            uuid,
            addr,
        }
    }

    /// The VM looked up: its UUID.
    pub fn found(&mut self, uuid: &str) {
        self.uuid = Some(uuid.to_owned());
    }

    /// The VM attached: its name, as QEMU gives it, unless it has none. QEMU gives a VM started
    /// without `-name` the name "QEMU <version>" (ui/dbus.c), which would name them all alike:
    /// the name known before stays then, if any.
    pub fn named(&mut self, name: &str) {
        let unnamed = name.is_empty()
            || name
                .strip_prefix("QEMU ")
                .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()));
        if !unnamed {
            self.name = Some(name.to_owned());
        }
    }

    /// Refused `what`: `vm`, a VM the host does not run or its account does not name;
    /// `shadow`, watching its session without the right to; `consent`, watching it without the
    /// consent of its guest's user.
    pub fn refused(&self, what: &str) {
        record(
            USER_ACCT,
            what,
            &self.account,
            &self.fields(),
            self.addr,
            false,
        );
    }

    /// Its session starts, as the VM's user or watching it (`op=login` or `op=shadow`): recorded
    /// as ended (`USER_LOGOUT`) when the session this returns is dropped, however it ends.
    pub fn session(self, shadow: bool) -> Session {
        let op = if shadow { "shadow" } else { "login" };
        record(
            USER_LOGIN,
            op,
            &self.account,
            &self.fields(),
            self.addr,
            true,
        );
        Session { client: self, op }
    }

    fn fields(&self) -> [(&str, Value<'_>); 2] {
        [
            (
                "vm",
                self.name.as_deref().map_or(Value::Unknown, Value::Encoded),
            ),
            (
                "uuid",
                self.uuid.as_deref().map_or(Value::Unknown, Value::Bare),
            ),
        ]
    }
}

/// A session in the audit trail, until dropped.
pub struct Session {
    client: Client,
    op: &'static str,
}

impl Session {
    /// What records the devices the session's client attaches to the VM.
    pub fn devices(&self) -> Devices {
        Devices(self.client.clone())
    }
}

/// The devices a client attaches to the VM, in the audit trail.
#[derive(Clone)]
pub struct Devices(Client);

impl Devices {
    /// A USB device of the client attached to the VM (`op=usb-attach`), refused (the same,
    /// `res=failed`), or taken out (`op=usb-detach`). `device` is what the client says of it,
    /// its vendor and product ids and its name (field `device`), or, for its cameras and printers,
    /// the emulated device's ids and the name the client gives; `slot` the VM's usb-redir slot
    /// it took (field `resrc`), `None` when it took none.
    pub fn usb(&self, attach: bool, device: &str, slot: Option<&str>, ok: bool) {
        let client = &self.0;
        let [vm, uuid] = client.fields();
        let fields = [
            vm,
            uuid,
            ("device", Value::Encoded(device)),
            ("resrc", slot.map_or(Value::Unknown, Value::Bare)),
        ];
        let op = if attach { "usb-attach" } else { "usb-detach" };
        record(USER_DEVICE, op, &client.account, &fields, client.addr, ok);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let client = &self.client;
        record(
            USER_LOGOUT,
            self.op,
            &client.account,
            &client.fields(),
            client.addr,
            true,
        );
    }
}

/// A field's value, as the field dictionary types it.
#[derive(Clone, Copy)]
enum Value<'a> {
    /// `encoded`: quoted, or in hexadecimal.
    Encoded(&'a str),
    /// `alphanumeric` (a UUID, an id): as it is.
    Bare(&'a str),
    Unknown,
}

fn record(
    kind: u16,
    op: &str,
    account: &str,
    fields: &[(&str, Value<'_>)],
    addr: Option<IpAddr>,
    ok: bool,
) {
    let Some(Some(audit)) = AUDIT.get() else {
        return;
    };
    let text = message(op, account, fields, &audit.exe, addr, ok);
    match audit.queue.try_send(Request::Event(kind, text)) {
        // Room again: the events dropped meanwhile, if any, are logged.
        Ok(()) => {
            let dropped = audit.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                warn!(
                    dropped,
                    "audit events dropped while the audit queue was full"
                );
            }
        }
        // The kernel slower than the sessions (its backlog full, auditd stopped): the event is
        // dropped rather than the queue growing without end, and counted.
        Err(TrySendError::Full(_)) => {
            if audit.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                warn!("audit queue full: events dropped until there is room");
            }
        }
        // The thread gone (it never stops): nothing more to do.
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// The message's text, in the order and encoding of libaudit's `audit_log_acct_message`, the
/// server's fields between the account and the executable. libaudit writes `id=` for an
/// account without a name; without accounts, this server has neither, and writes `acct=?`.
fn message(
    op: &str,
    account: &str,
    fields: &[(&str, Value<'_>)],
    exe: &str,
    addr: Option<IpAddr>,
    ok: bool,
) -> String {
    let cut = |value: &str| -> Vec<u8> { value.as_bytes()[..value.len().min(MAX_VALUE)].to_vec() };
    let account = cut(account);
    // No account (a server without accounts): unknown, written `?` as the unknown hostname
    // and terminal are.
    let account = if account.is_empty() {
        "?".to_owned()
    } else {
        encode(&account)
    };
    let mut text = format!("op={op} acct={account}");
    for (name, value) in fields {
        let value = match *value {
            Value::Encoded(value) => encode(&cut(value)),
            // A UUID or an id, written as it is; anything else in it, encoded.
            Value::Bare(value)
                if value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) =>
            {
                String::from_utf8_lossy(&cut(value)).into_owned()
            }
            Value::Bare(value) => encode(&cut(value)),
            Value::Unknown => "?".to_owned(),
        };
        text.push_str(&format!(" {name}={value}"));
    }
    let addr = addr.map_or_else(|| "?".to_owned(), |a| a.to_canonical().to_string());
    let res = if ok { "success" } else { "failed" };
    text.push_str(&format!(
        " exe={exe} hostname=? addr={addr} terminal=? res={res}"
    ));
    text
}

/// A value quoted, or in hexadecimal when it holds a quote, a space, a control or a non-ASCII
/// byte (libaudit's `audit_value_needs_encoding` and `audit_encode_value`).
pub(crate) fn encode(value: &[u8]) -> String {
    if value
        .iter()
        .any(|&b| b == b'"' || !(0x21..=0x7e).contains(&b))
    {
        value.iter().map(|b| format!("{b:02X}")).collect()
    } else {
        // Only printable ASCII here.
        format!("\"{}\"", String::from_utf8_lossy(value))
    }
}

/// The netlink message of `kind` with `text`, its terminating NUL included, as libaudit's
/// `audit_send` makes it: asked for an acknowledgment, its length padded to 4 bytes.
fn frame(kind: u16, sequence: u32, text: &str) -> Vec<u8> {
    let payload = text.len() + 1;
    let length = (HEADER + payload).next_multiple_of(4);
    let mut frame = Vec::with_capacity(length);
    frame.extend_from_slice(&(length as u32).to_ne_bytes());
    frame.extend_from_slice(&kind.to_ne_bytes());
    frame.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    frame.extend_from_slice(&sequence.to_ne_bytes());
    // The port of the sender: the kernel fills it in.
    frame.extend_from_slice(&0u32.to_ne_bytes());
    frame.extend_from_slice(text.as_bytes());
    frame.resize(length, 0);
    frame
}

/// The kernel's answer to the message `sequence`: `Some(0)` when it took it, `Some(-errno)`
/// when it refused it; `None` for anything else.
fn answer(reply: &[u8], sequence: u32) -> Option<i32> {
    let field = |at: usize, size: usize| reply.get(at..at + size);
    let kind = u16::from_ne_bytes(field(4, 2)?.try_into().ok()?);
    let seq = u32::from_ne_bytes(field(8, 4)?.try_into().ok()?);
    if kind != NLMSG_ERROR || seq != sequence {
        return None;
    }
    Some(i32::from_ne_bytes(field(HEADER, 4)?.try_into().ok()?))
}

/// Where the thread sends its messages: the kernel's audit socket, or a test's.
trait Kernel {
    fn send(&mut self, frame: &[u8]) -> Result<(), Errno>;
    /// A datagram, and the netlink port it came from.
    fn receive(&mut self, buffer: &mut [u8]) -> Result<(usize, u32), Errno>;
}

struct Netlink(OwnedFd);

impl Kernel for Netlink {
    fn send(&mut self, frame: &[u8]) -> Result<(), Errno> {
        let kernel = SocketAddrNetlink::new(0, 0);
        rustix::net::sendto(&self.0, frame, SendFlags::empty(), &kernel).map(|_| ())
    }

    fn receive(&mut self, buffer: &mut [u8]) -> Result<(usize, u32), Errno> {
        let (received, _, from) = rustix::net::recvfrom(&self.0, buffer, RecvFlags::empty())?;
        // Not from a netlink address: not the kernel's.
        let port = from
            .and_then(|from| SocketAddrNetlink::try_from(from).ok())
            .map_or(u32::MAX, |from| from.pid());
        Ok((received, port))
    }
}

/// Send one message, retried when a signal interrupts it, and wait for the kernel's answer:
/// `Ok` when it took it, its error otherwise. An answer to an earlier message whose wait timed out,
/// or a datagram from another port than the kernel's (0), is skipped, as libaudit does.
fn send(
    kernel: &mut impl Kernel,
    frame: &[u8],
    sequence: u32,
    buffer: &mut [u8],
) -> Result<(), Errno> {
    loop {
        match kernel.send(frame) {
            Ok(()) => break,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e),
        }
    }
    loop {
        match kernel.receive(buffer) {
            Ok((received, 0)) => match answer(&buffer[..received], sequence) {
                Some(0) => return Ok(()),
                Some(error) => return Err(Errno::from_raw_os_error(-error)),
                None => {}
            },
            Ok(_) => {}
            Err(Errno::INTR) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Why an event was not recorded, for the server's log.
fn why(error: Errno) -> &'static str {
    match error {
        Errno::PERM => "audit event not recorded: no CAP_AUDIT_WRITE",
        Errno::CONNREFUSED => "audit event not recorded: not in the host's user namespace",
        Errno::AGAIN => "audit event not recorded: the kernel did not answer in time",
        _ => "audit event not recorded",
    }
}

/// Send the events in order, each acknowledged by the kernel.
fn run(kernel: &mut impl Kernel, requests: mpsc::Receiver<Request>) {
    let mut sequence = 0u32;
    // The first failure of each kind is worth a warning, not every event's.
    let mut warned = HashSet::new();
    let mut buffer = vec![0u8; 8192];
    for request in requests {
        let (kind, text) = match request {
            Request::Event(kind, text) => (kind, text),
            Request::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        };
        sequence = sequence.wrapping_add(1);
        let Err(error) = send(kernel, &frame(kind, sequence, &text), sequence, &mut buffer) else {
            continue;
        };
        if warned.insert(error) {
            warn!(%error, "{}; later ones at debug level", why(error));
        } else {
            debug!(%error, "{}", why(error));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn values_as_libaudit_encodes_them() {
        assert_eq!(encode(b"alice"), "\"alice\"");
        assert_eq!(
            encode(b"https://login.microsoftonline.com/t/v2.0|sub"),
            "\"https://login.microsoftonline.com/t/v2.0|sub\""
        );
        // A space, a quote, a control, a non-ASCII byte: hexadecimal, unquoted.
        assert_eq!(encode(b"Jo Ann"), "4A6F20416E6E");
        assert_eq!(encode(b"a\"b"), "612262");
        assert_eq!(encode(b"a\nb"), "610A62");
        assert_eq!(encode("é".as_bytes()), "C3A9");
    }

    #[test]
    fn a_message() {
        let addr = "::ffff:198.51.100.7".parse().ok();
        assert_eq!(
            message(
                "shadow",
                "alice",
                &[
                    ("vm", Value::Encoded("win 11")),
                    ("uuid", Value::Bare("b8ff54ee-77f5-43dd-aa19-de8eaed5eb75"))
                ],
                "\"/usr/bin/qemu-dbus-webrtc\"",
                addr,
                true
            ),
            "op=shadow acct=\"alice\" vm=77696E203131 uuid=b8ff54ee-77f5-43dd-aa19-de8eaed5eb75 \
             exe=\"/usr/bin/qemu-dbus-webrtc\" hostname=? addr=198.51.100.7 terminal=? res=success"
        );
        assert_eq!(
            message("password", "Jo Ann", &[], "\"x\"", None, false),
            "op=password acct=4A6F20416E6E exe=\"x\" hostname=? addr=? terminal=? res=failed"
        );
    }

    #[test]
    fn a_usb_device() {
        assert_eq!(
            message(
                "usb-attach",
                "alice",
                &[
                    ("vm", Value::Encoded("win11")),
                    ("uuid", Value::Unknown),
                    ("device", Value::Encoded("1050:0407 YubiKey")),
                    ("resrc", Value::Bare("redir0")),
                ],
                "\"x\"",
                None,
                true
            ),
            "op=usb-attach acct=\"alice\" vm=\"win11\" uuid=? \
             device=313035303A3034303720597562694B6579 resrc=redir0 \
             exe=\"x\" hostname=? addr=? terminal=? res=success"
        );
        // Not an id: encoded.
        assert!(
            message(
                "usb-attach",
                "a",
                &[("resrc", Value::Bare("a b"))],
                "\"x\"",
                None,
                true
            )
            .contains(" resrc=612062 ")
        );
    }

    #[test]
    fn no_account() {
        assert!(message("login", "", &[], "\"x\"", None, true).starts_with("op=login acct=? "));
    }

    /// A client's account, however long, keeps the message short.
    #[test]
    fn a_long_account_is_cut() {
        let text = message("password", &"a".repeat(10_000), &[], "\"x\"", None, false);
        assert!(text.contains(&format!("acct=\"{}\"", "a".repeat(MAX_VALUE))));
        assert!(text.len() < 400);
        // A VM's name too, which a broker gives.
        let long = "v".repeat(10_000);
        let text = message(
            "vm",
            "a",
            &[("vm", Value::Encoded(&long))],
            "\"x\"",
            None,
            false,
        );
        assert!(text.len() < 400);
    }

    /// What the server knows of the VM: the name the client gave, or the UUID; both once
    /// attached.
    #[test]
    fn the_vm_known() {
        let fields = |client: &Client| {
            client
                .fields()
                .iter()
                .map(|(name, value)| match value {
                    Value::Encoded(v) | Value::Bare(v) => format!("{name}={v}"),
                    Value::Unknown => format!("{name}=?"),
                })
                .collect::<Vec<_>>()
        };
        let uuid = "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75";
        let mut client = Client::new("alice", "win11", None);
        assert_eq!(fields(&client), ["vm=win11", "uuid=?"]);
        client.found(uuid);
        assert_eq!(fields(&client), ["vm=win11", &format!("uuid={uuid}")]);
        let mut client = Client::new("alice", &uuid.to_uppercase(), None);
        assert_eq!(fields(&client), ["vm=?", &format!("uuid={uuid}")]);
        client.named("win11");
        assert_eq!(fields(&client), ["vm=win11", &format!("uuid={uuid}")]);
        // A VM without a name of its own: QEMU's default, or none, is not one.
        let mut client = Client::new("alice", uuid, None);
        client.named("QEMU 11.1.3");
        client.named("");
        assert_eq!(fields(&client), ["vm=?", &format!("uuid={uuid}")]);
        let mut client = Client::new("alice", "win11", None);
        client.named("QEMU 11.1.3");
        assert_eq!(fields(&client), ["vm=win11", "uuid=?"]);
    }

    #[test]
    fn the_netlink_frame() {
        let frame = frame(USER_LOGIN, 7, "op=x");
        // 16 bytes of header, "op=x" and its NUL, padded to 24.
        assert_eq!(frame.len(), 24);
        assert_eq!(u32::from_ne_bytes(frame[0..4].try_into().unwrap()), 24);
        assert_eq!(u16::from_ne_bytes(frame[4..6].try_into().unwrap()), 1112);
        assert_eq!(u16::from_ne_bytes(frame[6..8].try_into().unwrap()), 0x5);
        assert_eq!(u32::from_ne_bytes(frame[8..12].try_into().unwrap()), 7);
        assert_eq!(&frame[16..21], b"op=x\0");
    }

    fn reply(kind: u16, seq: u32, error: i32) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&36u32.to_ne_bytes());
        r.extend_from_slice(&kind.to_ne_bytes());
        r.extend_from_slice(&0u16.to_ne_bytes());
        r.extend_from_slice(&seq.to_ne_bytes());
        r.extend_from_slice(&0u32.to_ne_bytes());
        r.extend_from_slice(&error.to_ne_bytes());
        r.extend_from_slice(&[0; 16]);
        r
    }

    #[test]
    fn the_kernels_answer() {
        assert_eq!(answer(&reply(NLMSG_ERROR, 3, 0), 3), Some(0));
        assert_eq!(answer(&reply(NLMSG_ERROR, 3, -1), 3), Some(-1));
        // Another message's answer, or not an answer.
        assert_eq!(answer(&reply(NLMSG_ERROR, 2, 0), 3), None);
        assert_eq!(answer(&reply(1000, 3, 0), 3), None);
        assert_eq!(answer(&[0; 8], 3), None);
    }

    /// A kernel that answers as scripted: its sends' results, then its datagrams.
    #[derive(Default)]
    struct Script {
        sends: VecDeque<Result<(), Errno>>,
        datagrams: VecDeque<Result<(Vec<u8>, u32), Errno>>,
        sent: usize,
    }

    impl Kernel for Script {
        fn send(&mut self, _: &[u8]) -> Result<(), Errno> {
            self.sent += 1;
            self.sends.pop_front().unwrap_or(Ok(()))
        }

        fn receive(&mut self, buffer: &mut [u8]) -> Result<(usize, u32), Errno> {
            let (datagram, port) = self.datagrams.pop_front().unwrap_or(Err(Errno::AGAIN))?;
            buffer[..datagram.len()].copy_from_slice(&datagram);
            Ok((datagram.len(), port))
        }
    }

    #[test]
    fn the_answer_to_this_message() {
        let mut buffer = vec![0; 128];
        // An earlier message's late answer, a datagram from another port, a signal: skipped.
        let mut kernel = Script {
            datagrams: VecDeque::from([
                Ok((reply(NLMSG_ERROR, 4, 0), 0)),
                Ok((reply(NLMSG_ERROR, 5, -13), 4242)),
                Err(Errno::INTR),
                Ok((reply(NLMSG_ERROR, 5, -1), 0)),
            ]),
            ..Default::default()
        };
        assert_eq!(send(&mut kernel, b"x", 5, &mut buffer), Err(Errno::PERM));
        // Interrupted twice before it went: sent again, then taken.
        let mut kernel = Script {
            sends: VecDeque::from([Err(Errno::INTR), Err(Errno::INTR)]),
            datagrams: VecDeque::from([Ok((reply(NLMSG_ERROR, 6, 0), 0))]),
            ..Default::default()
        };
        assert_eq!(send(&mut kernel, b"x", 6, &mut buffer), Ok(()));
        assert_eq!(kernel.sent, 3);
        // No answer in time.
        let mut kernel = Script::default();
        assert_eq!(send(&mut kernel, b"x", 7, &mut buffer), Err(Errno::AGAIN));
    }

    /// The events go in order, a flush answered once those before it went.
    #[test]
    fn events_in_order() {
        let (queue, requests) = mpsc::sync_channel(8);
        let (done, flushed) = mpsc::channel();
        queue.send(Request::Event(USER_LOGIN, "a".into())).unwrap();
        queue.send(Request::Event(USER_LOGOUT, "b".into())).unwrap();
        queue.send(Request::Flush(done)).unwrap();
        drop(queue);
        let mut kernel = Script {
            datagrams: VecDeque::from([
                Ok((reply(NLMSG_ERROR, 1, 0), 0)),
                Ok((reply(NLMSG_ERROR, 2, 0), 0)),
            ]),
            ..Default::default()
        };
        run(&mut kernel, requests);
        assert_eq!(kernel.sent, 2);
        assert!(kernel.datagrams.is_empty());
        assert!(flushed.try_recv().is_ok());
    }

    /// Against the real kernel, which takes it: run as root, or with CAP_AUDIT_WRITE
    /// (`cargo test -- --ignored`); the record lands in the audit trail.
    #[test]
    #[ignore]
    fn the_kernel_takes_an_event() {
        let socket = rustix::net::socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(netlink::AUDIT),
        )
        .unwrap();
        rustix::net::sockopt::set_socket_timeout(
            &socket,
            rustix::net::sockopt::Timeout::Recv,
            Some(ANSWER_TIME),
        )
        .unwrap();
        let text = message(
            "test",
            "qdw-test",
            &[("vm", Value::Unknown)],
            "\"x\"",
            None,
            true,
        );
        let mut buffer = vec![0; 8192];
        let sent = send(
            &mut Netlink(socket),
            &frame(USER_ACCT, 1, &text),
            1,
            &mut buffer,
        );
        assert_eq!(sent, Ok(()));
    }
}
