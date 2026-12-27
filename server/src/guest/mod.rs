// SPDX-License-Identifier: MPL-2.0

//! What the guest agent brings: the clipboard, and the consent of the guest's user before
//! someone else watches. And the client's USB devices and
//! cameras, and its IPP printers, through QEMU's usb-redir rather than the agent.

pub mod agent;
pub mod clipboard;
pub mod consent;
pub mod ipp;
pub mod ippusb;
pub mod usb;
pub mod usbkeys;
pub mod usbredir;
pub mod uvc;
