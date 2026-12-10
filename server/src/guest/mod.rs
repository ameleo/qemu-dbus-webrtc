// SPDX-License-Identifier: MPL-2.0

//! What the guest agent brings: the clipboard, and the client's printers in the guest; and the
//! consent of the guest's user before someone else watches. And the client's USB devices and
//! cameras, and a tablet for the pointer on every screen, through QEMU's usb-redir rather than
//! the agent.

pub mod agent;
pub mod clipboard;
pub mod consent;
pub mod printers;
pub mod tablet;
pub mod usb;
pub mod usbredir;
pub mod uvc;
