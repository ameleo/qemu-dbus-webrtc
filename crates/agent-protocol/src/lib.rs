// SPDX-License-Identifier: MIT OR Apache-2.0

//! The D-Bus contract between a guest agent and its host.
//!
//! # Transport
//!
//! The host and the agent talk over a peer-to-peer D-Bus connection that runs
//! on the virtio-serial port [`PORT_NAME`]. On the host, the port is a
//! `-chardev dbus`, which QEMU exposes as `org.qemu.Display1.Chardev`:
//!
//! ```text
//! -device virtio-serial-pci,id=virtserial1
//! -chardev dbus,id=agent0,name=fr.ameleo.agent.0
//! -device virtserialport,name=fr.ameleo.agent.0,chardev=agent0,bus=virtserial1.0,nr=1
//! ```
//!
//! The host is the D-Bus client and starts the SASL handshake with
//! `AUTH ANONYMOUS`; the agent is the D-Bus server. Every new handshake on the
//! stream starts a new session, and the agent then drops all per-session
//! state, such as clipboard ownership and transfers in progress.
//!
//! # Objects
//!
//! * The agent exports [`AGENT_PATH`], with the core interface and one
//!   interface per channel.
//! * The host exports [`HOST_PATH`], with the interfaces the agent calls back,
//!   for example to fetch clipboard data.
//!
//! # Conventions
//!
//! * Text is UTF-8 with `\n` line endings on the wire. The agent converts it
//!   to the guest's conventions.
//! * Interfaces are versioned by name (`...1`). An incompatible change creates
//!   a new interface; an existing signature never changes.

/// The virtio-serial port name (`-device virtserialport,name=...`).
pub const PORT_NAME: &str = "fr.ameleo.agent.0";

/// The object path where the agent exports all its interfaces.
pub const AGENT_PATH: &str = "/fr/ameleo/Agent";

/// The object path where the host exports all its interfaces.
pub const HOST_PATH: &str = "/fr/ameleo/Host";

pub mod iface {
    pub const AGENT: &str = "fr.ameleo.Agent1";
    pub const CLIPBOARD: &str = "fr.ameleo.Agent.Clipboard1";
    pub const FILE_CLIPBOARD: &str = "fr.ameleo.Agent.FileClipboard1";
    pub const HOST_CLIPBOARD: &str = "fr.ameleo.Host.Clipboard1";
    pub const HOST_FILE_CLIPBOARD: &str = "fr.ameleo.Host.FileClipboard1";
    pub const CONSENT: &str = "fr.ameleo.Agent.Consent1";
    pub const HOST_CONSENT: &str = "fr.ameleo.Host.Consent1";
}

/// Clipboard MIME types that the agent understands.
pub mod mime {
    pub const TEXT: &str = "text/plain;charset=utf-8";
    pub const PNG: &str = "image/png";
    pub const BMP: &str = "image/bmp";
    /// A file list in the MS-RDPECLIP format. The type name is the Windows
    /// and RDP clipboard format name. The data is a CLIPRDR_FILELIST
    /// (MS-RDPECLIP 2.2.5.2.3): a `cItems: u32` in little endian, followed by
    /// `cItems` FILEDESCRIPTORW structures of 592 bytes each. Names are
    /// relative and `\` separated, and each directory comes before its
    /// content. File data is read with `FileClipboard1.FileContents`.
    pub const FILE_LIST: &str = "FileGroupDescriptorW";
}

/// File clipboard constants (MS-RDPECLIP 2.2.5.3).
pub mod file_contents {
    /// `dwFlags`: return the file size, as 8 bytes in little endian.
    pub const SIZE: u32 = 0x1;
    /// `dwFlags`: return `requested` bytes starting at `position`.
    pub const RANGE: u32 = 0x2;
    /// The largest `requested` value honored in a single call.
    pub const MAX_RANGE: u32 = 4 * 1024 * 1024;
    /// The size of one FILEDESCRIPTORW structure.
    pub const DESCRIPTOR_SIZE: usize = 592;
}

/// Errors returned by the agent.
#[derive(zbus::DBusError, Debug)]
#[zbus(prefix = "fr.ameleo.Agent.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The user session is locked, so the request is refused.
    SessionLocked(String),
    /// There is not enough disk space. The message holds the number of free
    /// bytes.
    NotEnoughSpace(String),
    InvalidArgument(String),
    NotFound(String),
    /// The guest clipboard no longer holds the requested data.
    NoData(String),
    Failed(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The core interface: the agent's identity and the channels it supports.
#[zbus::proxy(
    interface = "fr.ameleo.Agent1",
    default_service = "fr.ameleo.Agent",
    default_path = "/fr/ameleo/Agent"
)]
pub trait Agent {
    /// The agent version.
    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;

    /// The channel interfaces that this agent implements.
    #[zbus(property)]
    fn channels(&self) -> zbus::Result<Vec<String>>;

    /// True while the guest session is locked, or while the logon screen is
    /// shown.
    #[zbus(property)]
    fn session_locked(&self) -> zbus::Result<bool>;

    /// Tells the agent that the remote client went away. The agent drops
    /// clipboard ownership, aborts transfers and locks the guest session, but
    /// keeps the D-Bus session open. Call it when the remote client
    /// disconnects.
    fn reset(&self) -> zbus::Result<()>;
}

/// The clipboard, agent side.
///
/// The ownership model is the same as QEMU's `Display1.Clipboard`: whoever
/// copied last owns the clipboard and announces the MIME types it can
/// provide. The other side fetches the data on demand.
#[zbus::proxy(
    interface = "fr.ameleo.Agent.Clipboard1",
    default_service = "fr.ameleo.Agent",
    default_path = "/fr/ameleo/Agent"
)]
pub trait Clipboard {
    /// Tells the agent that the host now owns the clipboard. When a guest app
    /// pastes, the agent fetches the data with
    /// `fr.ameleo.Host.Clipboard1.Request`.
    fn grab(&self, serial: u32, mimes: Vec<String>) -> zbus::Result<()>;

    /// Tells the agent that the host gives up clipboard ownership.
    fn release(&self) -> zbus::Result<()>;

    /// Fetches the guest clipboard data in one of the announced types.
    fn request(&self, mimes: Vec<String>) -> zbus::Result<(String, Vec<u8>)>;

    /// The largest payload the host accepts, or -1 for no limit.
    #[zbus(property)]
    fn max_size(&self) -> zbus::Result<i32>;
    #[zbus(property)]
    fn set_max_size(&self, value: i32) -> zbus::Result<()>;

    /// Emitted when the guest clipboard changes.
    #[zbus(signal)]
    fn grabbed(&self, serial: u32, mimes: Vec<String>) -> zbus::Result<()>;

    /// Emitted when the guest clipboard is emptied or no longer holds
    /// anything the agent can export.
    #[zbus(signal)]
    fn released(&self) -> zbus::Result<()>;
}

/// The clipboard, host side. The agent calls it when a guest app pastes.
#[zbus::proxy(
    interface = "fr.ameleo.Host.Clipboard1",
    default_service = "fr.ameleo.Host",
    default_path = "/fr/ameleo/Host"
)]
pub trait HostClipboard {
    fn request(&self, serial: u32, mimes: Vec<String>) -> zbus::Result<(String, Vec<u8>)>;
}

/// File contents for a [`mime::FILE_LIST`] clipboard. The calls match the
/// MS-RDPECLIP File Contents Request and Lock/Unlock Clipboard Data PDUs.
///
/// Both sides implement the interface with the same signature: the agent as
/// `fr.ameleo.Agent.FileClipboard1`, for files copied in the guest, and the
/// host as `fr.ameleo.Host.FileClipboard1`, for files copied on the client
/// and pasted in the guest.
///
/// * `lindex` is the index of the file in the file list returned for the
///   grab.
/// * `flags` is [`file_contents::SIZE`] or [`file_contents::RANGE`].
/// * When `has_clip_data_id` is true, the request refers to the clipboard
///   content frozen by `LockClipData(clip_data_id)`; otherwise it refers to
///   the current content.
#[zbus::proxy(
    interface = "fr.ameleo.Agent.FileClipboard1",
    default_service = "fr.ameleo.Agent",
    default_path = "/fr/ameleo/Agent"
)]
pub trait FileClipboard {
    /// Freezes the current clipboard content under `clip_data_id`: its file
    /// contents stay readable after the clipboard changes, until the content
    /// is unlocked. This call may come before the file list is requested.
    fn lock_clip_data(&self, clip_data_id: u32) -> zbus::Result<()>;
    fn unlock_clip_data(&self, clip_data_id: u32) -> zbus::Result<()>;
    fn file_contents(
        &self,
        lindex: i32,
        flags: u32,
        position: u64,
        requested: u32,
        clip_data_id: u32,
        has_clip_data_id: bool,
    ) -> zbus::Result<Vec<u8>>;
}

/// The host side of [`FileClipboardProxy`]. The agent calls it when a guest app
/// pastes files that the host announced.
#[zbus::proxy(
    interface = "fr.ameleo.Host.FileClipboard1",
    default_service = "fr.ameleo.Host",
    default_path = "/fr/ameleo/Host"
)]
pub trait HostFileClipboard {
    fn lock_clip_data(&self, clip_data_id: u32) -> zbus::Result<()>;
    fn unlock_clip_data(&self, clip_data_id: u32) -> zbus::Result<()>;
    fn file_contents(
        &self,
        lindex: i32,
        flags: u32,
        position: u64,
        requested: u32,
        clip_data_id: u32,
        has_clip_data_id: bool,
    ) -> zbus::Result<Vec<u8>>;
}

/// What the host asks the user's consent for: [`ConsentProxy::ask`]'s `kind`.
pub mod consent {
    /// Someone else sees the guest's screens (and hears its sound), and nothing more.
    pub const VIEW: u32 = 1;
    /// Someone else's keyboard and pointer act in the guest, besides the user's own.
    pub const CONTROL: u32 = 2;
    /// How long the user has to answer: past it, the agent answers no.
    pub const TIMEOUT_SECS: u32 = 30;
    /// The longest `who` the host sends, in characters; the agent cuts a longer one.
    pub const WHO_MAX: usize = 128;
}

/// The consent of the user signed in to the guest's session, before someone
/// else watches it or takes control of it (shadowing, remote assistance).
///
/// Only the agent asks, on the user's own desktop: the host never decides
/// for the user, and the remote client is not where consent is given.
///
/// 1. The host calls `Ask(id, kind, who)`. `id` names the request; the host
///    chooses it, unique for the D-Bus session. `kind` is one of the
///    [`consent`] kinds; `who` names the person asking, as the host knows
///    them (at most [`consent::WHO_MAX`] characters, shown as plain text).
/// 2. The agent shows the request on the user's desktop and answers once,
///    with `fr.ameleo.Host.Consent1.Answered(id, granted)`. It answers false
///    at once when no user is signed in, the session is locked, or the
///    logon screen is shown; false to a request that comes while another is
///    shown; and false after [`consent::TIMEOUT_SECS`] without an answer.
///    The request says it comes from remote access, and its default is no:
///    no key typed before it appeared answers it.
/// 3. While a consent it granted lasts, the agent shows the user who sees
///    or controls their session, with a way to stop it. When the user stops
///    it, the agent calls `fr.ameleo.Host.Consent1.Stopped(id)`.
/// 4. The host calls `End(id)` when what `id` granted is over (the person
///    left, or the host ended it), or to withdraw a request not answered
///    yet. The agent then removes what it shows for `id`, and sends nothing
///    more for it.
///
/// The host asks `CONTROL` only for a person whose `VIEW` consent lasts.
///
/// A consent belongs to the user who gave it, in their session: when the
/// session locks, its user signs out, or another user's session takes the
/// screen, the agent calls `Stopped` for every consent it granted. A new
/// D-Bus session drops them all, on both sides, without a call. Stopping a
/// view consent stops the control consent granted to the same person too:
/// the host ends both.
///
/// The agent lists `fr.ameleo.Agent.Consent1` in `Agent1.Channels` when it
/// implements it; the host asks nothing of an agent that does not.
#[zbus::proxy(
    interface = "fr.ameleo.Agent.Consent1",
    default_service = "fr.ameleo.Agent",
    default_path = "/fr/ameleo/Agent"
)]
pub trait Consent {
    /// Asks the signed-in user whether `who` may do `kind`. Returns at once;
    /// the answer comes through `fr.ameleo.Host.Consent1.Answered`.
    fn ask(&self, id: u32, kind: u32, who: &str) -> zbus::Result<()>;
    /// What `id` granted is over, or its request is withdrawn.
    fn end(&self, id: u32) -> zbus::Result<()>;
}

/// The host side of [`ConsentProxy`]: the user's answers, and their stops.
#[zbus::proxy(
    interface = "fr.ameleo.Host.Consent1",
    default_service = "fr.ameleo.Host",
    default_path = "/fr/ameleo/Host"
)]
pub trait HostConsent {
    /// The answer to `Ask(id)`, sent once.
    fn answered(&self, id: u32, granted: bool) -> zbus::Result<()>;
    /// The user stopped what `id` granted, or it no longer holds (the
    /// session locked, or its user changed).
    fn stopped(&self, id: u32) -> zbus::Result<()>;
}
