// SPDX-License-Identifier: MPL-2.0

//! What a session may exchange between the client and the VM besides the session itself (the
//! screen, the VM's sound, the keyboard and the pointer): decided by the broker for each
//! connection, enforced here. The VM's definition and the guest's own policies still apply.

use qdw_protocol::{broker, v1};

/// Which USB devices the client may attach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Usb {
    #[default]
    None,
    /// Those whose interfaces are a security key's or a smart card reader's
    /// (`guest::usbkeys`).
    SecurityKeys,
    All,
}

/// What a session may exchange. The default is nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exchanges {
    /// Text and images.
    pub clipboard_to_vm: bool,
    pub clipboard_from_vm: bool,
    /// Files, by the clipboard.
    pub files_to_vm: bool,
    pub files_from_vm: bool,
    pub printing: bool,
    pub scanning: bool,
    pub usb: Usb,
    pub camera: bool,
    pub microphone: bool,
}

impl Exchanges {
    /// Nothing refused here: the VM's definition alone decides.
    pub const ALL: Self = Self {
        clipboard_to_vm: true,
        clipboard_from_vm: true,
        files_to_vm: true,
        files_from_vm: true,
        printing: true,
        scanning: true,
        usb: Usb::All,
        camera: true,
        microphone: true,
    };

    /// As a `Connect` says; all from a broker that does not decide it.
    pub fn from_broker(exchanges: Option<&broker::v1::Exchanges>) -> Self {
        use broker::v1::exchanges::Usb as Told;
        let Some(told) = exchanges else {
            return Self::ALL;
        };
        Self {
            clipboard_to_vm: told.clipboard_to_vm,
            clipboard_from_vm: told.clipboard_from_vm,
            files_to_vm: told.files_to_vm,
            files_from_vm: told.files_from_vm,
            printing: told.printing,
            scanning: told.scanning,
            // A value this host does not know, from a later broker, is none.
            usb: match Told::try_from(told.usb) {
                Ok(Told::All) => Usb::All,
                Ok(Told::SecurityKeys) => Usb::SecurityKeys,
                Ok(Told::None) | Err(_) => Usb::None,
            },
            camera: told.camera,
            microphone: told.microphone,
        }
    }

    /// As the offer tells the client.
    pub fn for_client(self) -> v1::Exchanges {
        use v1::exchanges::Usb as Told;
        v1::Exchanges {
            clipboard_to_vm: self.clipboard_to_vm,
            clipboard_from_vm: self.clipboard_from_vm,
            files_to_vm: self.files_to_vm,
            files_from_vm: self.files_from_vm,
            printing: self.printing,
            scanning: self.scanning,
            usb: match self.usb {
                Usb::None => Told::None,
                Usb::SecurityKeys => Told::SecurityKeys,
                Usb::All => Told::All,
            }
            .into(),
            camera: self.camera,
            microphone: self.microphone,
        }
    }

    /// Whether something may take one of the VM's usb-redir slots.
    pub fn takes_slots(self) -> bool {
        self.printing || self.scanning || self.camera || self.usb != Usb::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broker_that_decides_nothing_refuses_nothing() {
        assert_eq!(Exchanges::from_broker(None), Exchanges::ALL);
    }

    #[test]
    fn what_the_broker_leaves_out_is_refused() {
        let told = broker::v1::Exchanges::default();
        let exchanges = Exchanges::from_broker(Some(&told));
        assert_eq!(exchanges, Exchanges::default());
        assert!(!exchanges.takes_slots());
        assert_eq!(exchanges.for_client(), v1::Exchanges::default());
    }

    /// Each right reaches the host and the client under its own name.
    #[test]
    fn each_right_is_its_own() {
        type Set = (fn(&mut broker::v1::Exchanges), fn(&mut v1::Exchanges));
        let rights: [Set; 8] = [
            (|b| b.clipboard_to_vm = true, |c| c.clipboard_to_vm = true),
            (
                |b| b.clipboard_from_vm = true,
                |c| c.clipboard_from_vm = true,
            ),
            (|b| b.files_to_vm = true, |c| c.files_to_vm = true),
            (|b| b.files_from_vm = true, |c| c.files_from_vm = true),
            (|b| b.printing = true, |c| c.printing = true),
            (|b| b.scanning = true, |c| c.scanning = true),
            (|b| b.camera = true, |c| c.camera = true),
            (|b| b.microphone = true, |c| c.microphone = true),
        ];
        for (tell, expect) in rights {
            let mut told = broker::v1::Exchanges::default();
            let mut expected = v1::Exchanges::default();
            tell(&mut told);
            expect(&mut expected);
            assert_eq!(Exchanges::from_broker(Some(&told)).for_client(), expected);
        }
    }

    #[test]
    fn the_usb_levels() {
        for (told, usb) in [
            (0, Usb::None),
            (1, Usb::SecurityKeys),
            (2, Usb::All),
            (3, Usb::None),
        ] {
            let told = broker::v1::Exchanges {
                usb: told,
                ..Default::default()
            };
            assert_eq!(Exchanges::from_broker(Some(&told)).usb, usb);
        }
    }
}
