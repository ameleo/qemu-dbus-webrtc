// SPDX-License-Identifier: MPL-2.0

//! The client camera's controls as UVC controls: those of the camera terminal (exposure, focus,
//! zoom, pan and tilt, roll) and of a processing unit (backlight compensation, brightness,
//! contrast, hue, white balance), with their auto modes (USB Device Class Definition for Video
//! Devices 1.5, 4.2.2.1 and 4.2.2.3; selectors from A.9.4 and A.9.5).
//!
//! The client numbers and measures its controls as MS-RDPECAM, in Windows' units (KS property
//! sets CameraControl and VideoProcAmp): set 1 (1 exposure, 2 focus, 3 pan, 4 roll, 5 tilt,
//! 6 zoom), set 2 (1 backlight compensation, 2 brightness, 3 contrast, 4 hue, 5 white
//! balance); capabilities and modes 1 manual, 2 auto. UVC measures exposure in 100 µs (KS: log2
//! seconds), pan and tilt in arc seconds (KS: degrees), hue in hundredths of a degree (KS:
//! degrees); the rest in the same units.
//!
//! UNTESTED: whether Windows' UVC driver converts these units back to KS as the specifications
//! write them, or passes the values as they are; the conversions here follow the
//! specifications.

/// MS-RDPECAM's capability and mode bits.
pub const MANUAL: u8 = 1;
pub const AUTO: u8 = 2;

const CAMERA_CONTROL: u8 = 1;
const VIDEO_PROC_AMP: u8 = 2;

/// Request error codes (4.2.1.2, table 4-7), for the request error code control after a
/// stall.
pub mod error {
    pub const WRONG_STATE: u8 = 0x02;
    pub const OUT_OF_RANGE: u8 = 0x04;
    pub const INVALID_UNIT: u8 = 0x05;
    pub const INVALID_CONTROL: u8 = 0x06;
    pub const INVALID_REQUEST: u8 = 0x07;
    pub const INVALID_VALUE: u8 = 0x08;
    /// No code says a data stage too short for the control: the unknown one.
    pub const UNKNOWN: u8 = 0xFF;
}

/// The UVC entities that carry controls: the camera terminal and the processing unit.
pub const CAMERA_TERMINAL: u8 = 1;
pub const PROCESSING_UNIT: u8 = 4;

/// A control of the client's camera, as it announced it, with its mode and value now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Control {
    pub set: u8,
    pub property: u8,
    pub capabilities: u8,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub mode: u8,
    pub value: i32,
}

impl Control {
    /// Whether `other` is the same control, whatever their modes and values: the guest's
    /// descriptors and answers hold for both.
    pub fn same_as(&self, other: &Control) -> bool {
        let shape = |c: &Control| {
            (
                c.set,
                c.property,
                c.capabilities,
                c.min,
                c.max,
                c.step,
                c.default,
            )
        };
        shape(self) == shape(other)
    }
}

/// What the guest asks of a control: the client's control, its mode and value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Set {
    pub set: u8,
    pub property: u8,
    pub mode: u8,
    pub value: i32,
}

/// The UVC controls the camera can have.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Uvc {
    AeMode,
    Exposure,
    Focus,
    FocusAuto,
    Zoom,
    PanTilt,
    Roll,
    Backlight,
    Brightness,
    Contrast,
    ContrastAuto,
    Hue,
    HueAuto,
    WhiteBalance,
    WhiteBalanceAuto,
}

const ALL: [Uvc; 15] = [
    Uvc::AeMode,
    Uvc::Exposure,
    Uvc::Focus,
    Uvc::FocusAuto,
    Uvc::Zoom,
    Uvc::PanTilt,
    Uvc::Roll,
    Uvc::Backlight,
    Uvc::Brightness,
    Uvc::Contrast,
    Uvc::ContrastAuto,
    Uvc::Hue,
    Uvc::HueAuto,
    Uvc::WhiteBalance,
    Uvc::WhiteBalanceAuto,
];

impl Uvc {
    /// Its entity, selector and bit in the entity's bmControls (tables 3-6 and 3-8).
    fn address(self) -> (u8, u8, u8) {
        match self {
            Uvc::AeMode => (CAMERA_TERMINAL, 0x02, 1),
            Uvc::Exposure => (CAMERA_TERMINAL, 0x04, 3),
            Uvc::Focus => (CAMERA_TERMINAL, 0x06, 5),
            Uvc::FocusAuto => (CAMERA_TERMINAL, 0x08, 17),
            Uvc::Zoom => (CAMERA_TERMINAL, 0x0B, 9),
            Uvc::PanTilt => (CAMERA_TERMINAL, 0x0D, 11),
            Uvc::Roll => (CAMERA_TERMINAL, 0x0F, 13),
            Uvc::Backlight => (PROCESSING_UNIT, 0x01, 8),
            Uvc::Brightness => (PROCESSING_UNIT, 0x02, 0),
            Uvc::Contrast => (PROCESSING_UNIT, 0x03, 1),
            Uvc::ContrastAuto => (PROCESSING_UNIT, 0x13, 18),
            Uvc::Hue => (PROCESSING_UNIT, 0x06, 2),
            Uvc::HueAuto => (PROCESSING_UNIT, 0x10, 11),
            Uvc::WhiteBalance => (PROCESSING_UNIT, 0x0A, 6),
            Uvc::WhiteBalanceAuto => (PROCESSING_UNIT, 0x0B, 12),
        }
    }

    /// The client's control it stands for (for pan and tilt, pan; tilt is [`TILT`]).
    fn source(self) -> (u8, u8) {
        match self {
            Uvc::AeMode | Uvc::Exposure => (CAMERA_CONTROL, 1),
            Uvc::Focus | Uvc::FocusAuto => (CAMERA_CONTROL, 2),
            Uvc::PanTilt => (CAMERA_CONTROL, 3),
            Uvc::Roll => (CAMERA_CONTROL, 4),
            Uvc::Zoom => (CAMERA_CONTROL, 6),
            Uvc::Backlight => (VIDEO_PROC_AMP, 1),
            Uvc::Brightness => (VIDEO_PROC_AMP, 2),
            Uvc::Contrast | Uvc::ContrastAuto => (VIDEO_PROC_AMP, 3),
            Uvc::Hue | Uvc::HueAuto => (VIDEO_PROC_AMP, 4),
            Uvc::WhiteBalance | Uvc::WhiteBalanceAuto => (VIDEO_PROC_AMP, 5),
        }
    }

    /// Whether it sets the auto mode of its source rather than its value.
    fn is_mode(self) -> bool {
        matches!(
            self,
            Uvc::AeMode | Uvc::FocusAuto | Uvc::ContrastAuto | Uvc::HueAuto | Uvc::WhiteBalanceAuto
        )
    }

    /// Its value's bytes and signedness (wLength of tables 4-10 to 4-42).
    fn layout(self) -> (usize, bool) {
        match self {
            Uvc::AeMode | Uvc::FocusAuto | Uvc::ContrastAuto | Uvc::HueAuto => (1, false),
            Uvc::WhiteBalanceAuto => (1, false),
            Uvc::Exposure => (4, false),
            Uvc::PanTilt => (8, true),
            Uvc::Roll | Uvc::Brightness | Uvc::Hue => (2, true),
            Uvc::Focus | Uvc::Zoom | Uvc::Backlight | Uvc::Contrast | Uvc::WhiteBalance => {
                (2, false)
            }
        }
    }
}

/// The client's tilt: half of the pan and tilt control.
const TILT: (u8, u8) = (CAMERA_CONTROL, 5);

/// A value of the client in UVC's unit, within what the field holds.
fn to_uvc(uvc: Uvc, value: i32) -> i64 {
    let value = i64::from(value);
    match uvc {
        // 2^value seconds, in 100 µs; 0 is reserved.
        Uvc::Exposure => {
            let exposure = if value >= 0 {
                10_000i64.saturating_mul(1i64 << value.min(40))
            } else {
                10_000 >> (-value).min(40)
            };
            exposure.clamp(1, i64::from(u32::MAX))
        }
        Uvc::PanTilt => (value * 3600).clamp(i64::from(i32::MIN), i64::from(i32::MAX)),
        Uvc::Hue => (value * 100).clamp(i64::from(i16::MIN), i64::from(i16::MAX)),
        _ => match uvc.layout() {
            (2, true) => value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)),
            (2, false) => value.clamp(0, i64::from(u16::MAX)),
            _ => value,
        },
    }
}

/// A UVC value in the client's unit, to the nearest.
fn to_client(uvc: Uvc, value: i64) -> i32 {
    let near = |value: i64, unit: i64| -> i32 {
        let rounded = (value + unit.signum() * value.signum() * unit / 2) / unit;
        rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    };
    match uvc {
        Uvc::Exposure => (value.max(1) as f64 / 10_000.0).log2().round() as i32,
        Uvc::PanTilt => near(value, 3600),
        Uvc::Hue => near(value, 100),
        _ => value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    }
}

/// A step of the client in UVC's unit: at least 1.
fn step_to_uvc(uvc: Uvc, step: i32) -> i64 {
    match uvc {
        // Exposure's scale is not linear; zoom's resolution must be 1 (4.2.2.1.12).
        Uvc::Exposure | Uvc::Zoom => 1,
        _ => to_uvc(uvc, step.max(1)).max(1),
    }
}

/// Write a value in a field's bytes, little endian.
fn field(value: i64, bytes: usize) -> Vec<u8> {
    value.to_le_bytes()[..bytes].to_vec()
}

/// Read a field's bytes, little endian.
fn read(data: &[u8], bytes: usize, signed: bool) -> Option<i64> {
    let data = data.get(..bytes)?;
    let mut word = [0u8; 8];
    word[..bytes].copy_from_slice(data);
    let value = i64::from_le_bytes(word);
    Some(if signed && bytes < 8 {
        let shift = 64 - 8 * bytes as u32;
        (value << shift) >> shift
    } else {
        value
    })
}

/// The controls of a camera, as UVC sees them.
pub struct Controls {
    controls: Vec<Control>,
}

/// GET request codes (A.8).
const GET_CUR: u8 = 0x81;
const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const GET_RES: u8 = 0x84;
const GET_INFO: u8 = 0x86;
const GET_DEF: u8 = 0x87;

/// GET_INFO bits (4.1.2, table 4-3): GET and SET supported, disabled by an auto mode.
const INFO_GET: u8 = 0x01;
const INFO_SET: u8 = 0x02;
const INFO_DISABLED: u8 = 0x04;

impl Controls {
    pub fn new(controls: Vec<Control>) -> Self {
        Self { controls }
    }

    fn client(&self, (set, property): (u8, u8)) -> Option<&Control> {
        self.controls
            .iter()
            .find(|c| c.set == set && c.property == property)
    }

    fn client_mut(&mut self, (set, property): (u8, u8)) -> Option<&mut Control> {
        self.controls
            .iter_mut()
            .find(|c| c.set == set && c.property == property)
    }

    /// Whether the camera has this UVC control.
    fn has(&self, uvc: Uvc) -> bool {
        let source = self
            .client(uvc.source())
            .or_else(|| (uvc == Uvc::PanTilt).then(|| self.client(TILT)).flatten());
        match (uvc, source) {
            (_, None) => false,
            // The exposure's modes, whichever it has (GET_RES tells them).
            (Uvc::AeMode, Some(_)) => true,
            // Another auto control only if the client's has both modes.
            (_, Some(c)) if uvc.is_mode() => c.capabilities & (MANUAL | AUTO) == MANUAL | AUTO,
            _ => true,
        }
    }

    /// An entity's bmControls, 3 bytes.
    pub fn bitmap(&self, entity: u8) -> [u8; 3] {
        let mut bits = 0u32;
        for uvc in ALL {
            let (on, _, bit) = uvc.address();
            if on == entity && self.has(uvc) {
                bits |= 1 << bit;
            }
        }
        let [a, b, c, _] = bits.to_le_bytes();
        [a, b, c]
    }

    /// The zoom's range, for the camera terminal's focal lengths (table 3-6): none without
    /// zoom.
    pub fn focal_lengths(&self) -> (u16, u16) {
        match self.client(Uvc::Zoom.source()) {
            Some(zoom) => (
                to_uvc(Uvc::Zoom, zoom.min) as u16,
                to_uvc(Uvc::Zoom, zoom.max) as u16,
            ),
            None => (0, 0),
        }
    }

    fn find(&self, entity: u8, selector: u8) -> Option<Uvc> {
        ALL.into_iter().find(|&uvc| {
            let (on, at, _) = uvc.address();
            on == entity && at == selector && self.has(uvc)
        })
    }

    /// A GET request on an entity's control: its answer, or a stall with its error code.
    pub fn get(&self, entity: u8, selector: u8, request: u8) -> Result<Vec<u8>, u8> {
        let uvc = self.find(entity, selector).ok_or(error::INVALID_CONTROL)?;
        self.answer(uvc, request).ok_or(error::INVALID_REQUEST)
    }

    fn answer(&self, uvc: Uvc, request: u8) -> Option<Vec<u8>> {
        let (bytes, _) = uvc.layout();
        if uvc == Uvc::PanTilt {
            let pan = self.client(Uvc::PanTilt.source());
            let tilt = self.client(TILT);
            if request == GET_INFO {
                // One byte for the control (4.1.2, table 4-3): settable if either half is.
                let info = [pan, tilt]
                    .into_iter()
                    .flatten()
                    .filter_map(|axis| self.value_get(uvc, Some(axis), GET_INFO))
                    .fold(0, |info, byte| info | byte[0]);
                return Some(vec![info]);
            }
            let mut out = self.value_get(uvc, pan, request)?;
            out.extend(self.value_get(uvc, tilt, request)?);
            return Some(out);
        }
        let client = self.client(uvc.source())?;
        if uvc.is_mode() {
            let auto = client.mode & AUTO != 0;
            let can_auto = client.capabilities & AUTO != 0;
            let value = match (uvc, request) {
                (_, GET_INFO) => return Some(vec![INFO_GET | INFO_SET]),
                // Auto-exposure's modes (table 4-10): D0 manual, D1 auto.
                (Uvc::AeMode, GET_CUR) => 1 << u8::from(auto),
                (Uvc::AeMode, GET_RES) => {
                    u8::from(client.capabilities & MANUAL != 0) | u8::from(can_auto) << 1
                }
                (Uvc::AeMode, GET_DEF) => 1 << u8::from(can_auto),
                (_, GET_CUR) => u8::from(auto),
                (_, GET_DEF) => u8::from(can_auto),
                _ => return None,
            };
            return Some(field(i64::from(value), bytes));
        }
        self.value_get(uvc, Some(client), request)
    }

    /// A GET on a value control (half of pan and tilt for it): a stall for a request it
    /// does not take.
    fn value_get(&self, uvc: Uvc, client: Option<&Control>, request: u8) -> Option<Vec<u8>> {
        let bytes = if uvc == Uvc::PanTilt {
            4
        } else {
            uvc.layout().0
        };
        if request == GET_INFO {
            let client = client?;
            let mut info = INFO_GET;
            if client.capabilities & MANUAL != 0 {
                info |= INFO_SET;
            }
            if client.mode & AUTO != 0 && self.has_mode_control(uvc) {
                info |= INFO_DISABLED;
            }
            return Some(vec![info]);
        }
        let Some(client) = client else {
            // Half of pan and tilt that the client does not have: fixed at 0.
            return match request {
                GET_RES => Some(field(1, bytes)),
                GET_CUR | GET_MIN | GET_MAX | GET_DEF => Some(field(0, bytes)),
                _ => None,
            };
        };
        let value = match request {
            GET_CUR => to_uvc(uvc, client.value),
            GET_MIN => to_uvc(uvc, client.min),
            GET_MAX => to_uvc(uvc, client.max),
            GET_RES => step_to_uvc(uvc, client.step),
            GET_DEF => to_uvc(uvc, client.default),
            _ => return None,
        };
        Some(field(value, bytes))
    }

    fn has_mode_control(&self, uvc: Uvc) -> bool {
        let mode = match uvc {
            Uvc::Exposure => Uvc::AeMode,
            Uvc::Focus => Uvc::FocusAuto,
            Uvc::Contrast => Uvc::ContrastAuto,
            Uvc::Hue => Uvc::HueAuto,
            Uvc::WhiteBalance => Uvc::WhiteBalanceAuto,
            _ => return false,
        };
        self.has(mode)
    }

    /// Whether a value is one the control takes (4.2.2): within GET_MIN and GET_MAX, a whole
    /// number of GET_RES from GET_MIN.
    fn in_range(uvc: Uvc, client: &Control, value: i64) -> bool {
        let (min, max) = (to_uvc(uvc, client.min), to_uvc(uvc, client.max));
        (min..=max).contains(&value) && (value - min) % step_to_uvc(uvc, client.step) == 0
    }

    /// A SET_CUR on an entity's control: what to ask the client, or a stall with its error
    /// code.
    pub fn set(&mut self, entity: u8, selector: u8, data: &[u8]) -> Result<Vec<Set>, u8> {
        let uvc = self.find(entity, selector).ok_or(error::INVALID_CONTROL)?;
        let (bytes, signed) = uvc.layout();
        let mut asked = Vec::new();
        if uvc == Uvc::PanTilt {
            for (source, at) in [(uvc.source(), 0), (TILT, 4)] {
                let value = data
                    .get(at..)
                    .and_then(|data| read(data, 4, true))
                    .ok_or(error::UNKNOWN)?;
                match self.client(source) {
                    // The half the client lacks is fixed at 0 (`value_get`).
                    None if value != 0 => return Err(error::OUT_OF_RANGE),
                    None => {}
                    Some(client) => {
                        if client.capabilities & MANUAL == 0 {
                            return Err(error::INVALID_REQUEST);
                        }
                        if !Self::in_range(uvc, client, value) {
                            return Err(error::OUT_OF_RANGE);
                        }
                        // The half that changed: Windows sets both at once.
                        let wanted = to_client(uvc, value);
                        if wanted != client.value || client.mode != MANUAL {
                            asked.push((source, MANUAL, wanted));
                        }
                    }
                }
            }
        } else {
            let client = *self.client(uvc.source()).ok_or(error::INVALID_CONTROL)?;
            let raw = read(data, bytes, signed).ok_or(error::UNKNOWN)?;
            if uvc.is_mode() {
                let auto = if uvc == Uvc::AeMode {
                    // One mode bit; shutter and aperture priority are not offered.
                    match raw {
                        1 => false,
                        2 => true,
                        _ => return Err(error::INVALID_VALUE),
                    }
                } else {
                    raw != 0
                };
                let mode = if auto { AUTO } else { MANUAL };
                if client.capabilities & mode == 0 {
                    return Err(error::INVALID_VALUE);
                }
                asked.push((uvc.source(), mode, client.value));
            } else {
                if client.capabilities & MANUAL == 0 {
                    return Err(error::INVALID_REQUEST);
                }
                // A value under its auto mode (4.2.2.1.4 and the like): the guest leaves the
                // mode first.
                if client.mode & AUTO != 0 && self.has_mode_control(uvc) {
                    return Err(error::WRONG_STATE);
                }
                if !Self::in_range(uvc, &client, raw) {
                    return Err(error::OUT_OF_RANGE);
                }
                asked.push((uvc.source(), MANUAL, to_client(uvc, raw)));
            }
        }
        let mut sets = Vec::new();
        for ((set, property), mode, value) in asked {
            // Taken now: the client confirms or corrects it.
            if let Some(client) = self.client_mut((set, property)) {
                client.mode = mode;
                client.value = value;
            }
            sets.push(Set {
                set,
                property,
                mode,
                value,
            });
        }
        Ok(sets)
    }

    /// The client says a control's mode and value now.
    pub fn changed(&mut self, set: u8, property: u8, mode: u8, value: i32) {
        if let Some(client) = self.client_mut((set, property)) {
            client.mode = mode;
            client.value = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(set: u8, property: u8, min: i32, max: i32, value: i32) -> Control {
        Control {
            set,
            property,
            capabilities: MANUAL | AUTO,
            min,
            max,
            step: 1,
            default: value,
            mode: MANUAL,
            value,
        }
    }

    fn controls() -> Controls {
        Controls::new(vec![
            control(1, 1, -11, -2, -6),
            control(1, 3, -10, 10, 2),
            control(2, 2, -64, 64, 0),
            control(2, 4, -180, 180, 0),
        ])
    }

    /// Controls are the same whatever their modes and values, not across another range.
    /// GET_LEN, which no control here takes.
    const GET_LEN: u8 = 0x85;

    /// A value under its auto mode stalls in the wrong state, until the guest leaves the
    /// mode (4.2.2.1.4).
    #[test]
    fn auto_mode_holds_the_value() {
        let mut c = controls();
        c.set(1, 0x02, &[2]).unwrap();
        assert_eq!(
            c.set(1, 0x04, &156u32.to_le_bytes()),
            Err(error::WRONG_STATE)
        );
        c.set(1, 0x02, &[1]).unwrap();
        let sets = c.set(1, 0x04, &625u32.to_le_bytes()).unwrap();
        assert_eq!((sets[0].mode, sets[0].value), (MANUAL, -4));
    }

    /// A value outside GET_MIN and GET_MAX, or off GET_RES, stalls out of range; so does a
    /// tilt the camera lacks, fixed at 0.
    #[test]
    fn values_stay_in_range() {
        let mut c = controls();
        assert_eq!(
            c.set(4, 0x02, &65i16.to_le_bytes()),
            Err(error::OUT_OF_RANGE)
        );
        // Hue in hundredths of a degree, by whole degrees.
        assert_eq!(
            c.set(4, 0x06, &150i16.to_le_bytes()),
            Err(error::OUT_OF_RANGE)
        );
        assert!(c.set(4, 0x06, &(-200i16).to_le_bytes()).is_ok());
        let pan_tilt = |pan: i32, tilt: i32| {
            let mut data = pan.to_le_bytes().to_vec();
            data.extend_from_slice(&tilt.to_le_bytes());
            data
        };
        assert_eq!(c.set(1, 0x0D, &pan_tilt(36_000, 0)).unwrap()[0].value, 10);
        assert_eq!(
            c.set(1, 0x0D, &pan_tilt(39_600, 0)),
            Err(error::OUT_OF_RANGE)
        );
        assert_eq!(c.set(1, 0x0D, &pan_tilt(0, 3600)), Err(error::OUT_OF_RANGE));
        // Too short for the control.
        assert_eq!(c.set(4, 0x02, &[1]), Err(error::UNKNOWN));
    }

    #[test]
    fn controls_compare_by_shape() {
        let a = control(2, 2, -10, 10, 0);
        let mut b = a;
        b.mode = AUTO;
        b.value = 7;
        assert!(a.same_as(&b));
        assert!(!a.same_as(&control(2, 2, -10, 20, 0)));
        assert!(!a.same_as(&control(2, 3, -10, 10, 0)));
    }

    #[test]
    fn bitmaps_have_what_the_client_has() {
        let c = controls();
        // Auto-exposure mode, exposure, pan and tilt.
        assert_eq!(c.bitmap(CAMERA_TERMINAL), [0x0A, 0x08, 0x00]);
        // Brightness, hue, hue auto.
        assert_eq!(c.bitmap(PROCESSING_UNIT), [0x05, 0x08, 0x00]);
    }

    #[test]
    fn units_convert() {
        let c = controls();
        // 2^-6 s = 156 x 100 µs.
        assert_eq!(c.get(1, 0x04, GET_CUR), Ok(156u32.to_le_bytes().to_vec()));
        assert_eq!(to_client(Uvc::Exposure, 156), -6);
        // Pan 2° = 7200", tilt absent: 0.
        let mut pan_tilt = 7200i32.to_le_bytes().to_vec();
        pan_tilt.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(c.get(1, 0x0D, GET_CUR), Ok(pan_tilt));
        // One GET_INFO byte, though tilt is absent: get and set.
        assert_eq!(c.get(1, 0x0D, GET_INFO), Ok(vec![INFO_GET | INFO_SET]));
        // Hue -180° = -18000.
        assert_eq!(
            c.get(4, 0x06, GET_MIN),
            Ok((-18000i16).to_le_bytes().to_vec())
        );
        assert_eq!(to_client(Uvc::Hue, -17_951), -180);
    }

    #[test]
    fn sets_go_to_the_client() {
        let mut c = controls();
        let sets = c.set(4, 0x02, &(-5i16).to_le_bytes()).unwrap();
        assert_eq!(
            sets,
            [Set {
                set: 2,
                property: 2,
                mode: MANUAL,
                value: -5
            }]
        );
        assert_eq!(c.get(4, 0x02, GET_CUR), Ok((-5i16).to_le_bytes().to_vec()));
        // Auto exposure: the value stays, the mode changes, the value is disabled.
        let sets = c.set(1, 0x02, &[2]).unwrap();
        assert_eq!((sets[0].mode, sets[0].value), (AUTO, -6));
        assert_eq!(
            c.get(1, 0x04, GET_INFO),
            Ok(vec![INFO_GET | INFO_SET | INFO_DISABLED])
        );
        assert_eq!(c.get(1, 0x02, GET_CUR), Ok(vec![2]));
        // Pan moves, tilt (absent) stays: only pan goes.
        let mut pan_tilt = (-7200i32).to_le_bytes().to_vec();
        pan_tilt.extend_from_slice(&0i32.to_le_bytes());
        let sets = c.set(1, 0x0D, &pan_tilt).unwrap();
        assert_eq!((sets.len(), sets[0].property, sets[0].value), (1, 3, -2));
        // Shutter priority is not offered; a control the client lacks stalls.
        assert_eq!(c.set(1, 0x02, &[4]), Err(error::INVALID_VALUE));
        assert_eq!(c.get(4, 0x03, GET_CUR), Err(error::INVALID_CONTROL));
        assert_eq!(c.get(4, 0x02, GET_LEN), Err(error::INVALID_REQUEST));
    }
}
