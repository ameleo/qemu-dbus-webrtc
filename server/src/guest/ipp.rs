// SPDX-License-Identifier: MPL-2.0

//! IPP messages (RFC 8010, the encoding) as far as the relay of a client's printer needs them:
//! read and written back attribute by attribute, values left as bytes, so that the URIs naming
//! the printer can be rewritten between the guest's view of it and its real address.

use anyhow::{Context, Result, bail};

pub mod tag {
    pub const OPERATION: u8 = 0x01;
    pub const END: u8 = 0x03;
    pub const PRINTER: u8 = 0x04;
    pub const CHARSET: u8 = 0x47;
    pub const LANGUAGE: u8 = 0x48;
    #[cfg(test)]
    pub const KEYWORD: u8 = 0x44;
    pub const URI: u8 = 0x45;
    /// Out-of-band "no-value" (RFC 8010, 3.5.2).
    pub const NO_VALUE: u8 = 0x13;
}

/// One value of an attribute as on the wire: its tag, its name (empty for an additional value
/// or a collection's member), its value.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub tag: u8,
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

/// An attribute: its entries, the first one named, a collection's members included.
#[derive(Clone, Debug, PartialEq)]
pub struct Attribute {
    pub name: String,
    pub entries: Vec<Entry>,
}

impl Attribute {
    pub fn new(tag: u8, name: &str, value: &[u8]) -> Self {
        Self {
            name: name.into(),
            entries: vec![Entry {
                tag,
                name: name.as_bytes().to_vec(),
                value: value.to_vec(),
            }],
        }
    }
}

/// A group: its delimiter tag and attributes.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub tag: u8,
    pub attributes: Vec<Attribute>,
}

/// An IPP message: version, operation or status code, request id, groups, and the data after
/// the end-of-attributes tag.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub version: (u8, u8),
    pub code: u16,
    pub request_id: u32,
    pub groups: Vec<Group>,
    pub data: Vec<u8>,
}

/// Where the end-of-attributes tag of the message starting `bytes` ends: the length of its
/// operation part, `None` while it is incomplete.
pub fn operation_length(bytes: &[u8]) -> Option<usize> {
    let mut at = 8;
    loop {
        let t = *bytes.get(at)?;
        at += 1;
        if t == tag::END {
            return Some(at);
        }
        // A delimiter tag (RFC 8010, 3.5.1): 0x00 to 0x0F.
        if t < 0x10 {
            continue;
        }
        // The name, then the value: each a length and its bytes.
        for _ in 0..2 {
            let length = bytes.get(at..at + 2)?;
            at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
        }
    }
}

pub fn parse(bytes: &[u8]) -> Result<Message> {
    if bytes.len() < 9 {
        bail!("IPP message of {} bytes", bytes.len());
    }
    let mut message = Message {
        version: (bytes[0], bytes[1]),
        code: u16::from_be_bytes([bytes[2], bytes[3]]),
        request_id: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
        groups: Vec::new(),
        data: Vec::new(),
    };
    let mut at = 8;
    loop {
        let Some(&t) = bytes.get(at) else {
            bail!("IPP message without its end tag");
        };
        at += 1;
        if t == tag::END {
            message.data = bytes[at..].to_vec();
            return Ok(message);
        }
        if t < 0x10 {
            message.groups.push(Group {
                tag: t,
                attributes: Vec::new(),
            });
            continue;
        }
        let read = |at: &mut usize| -> Result<Vec<u8>> {
            let length = bytes.get(*at..*at + 2).context("short IPP attribute")?;
            let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
            *at += 2;
            let v = bytes
                .get(*at..*at + length)
                .context("short IPP attribute")?
                .to_vec();
            *at += length;
            Ok(v)
        };
        let name = read(&mut at)?;
        let value = read(&mut at)?;
        let group = message
            .groups
            .last_mut()
            .context("an IPP attribute before any group")?;
        let entry = Entry {
            tag: t,
            name: name.clone(),
            value,
        };
        match group.attributes.last_mut() {
            Some(last) if name.is_empty() => last.entries.push(entry),
            _ => group.attributes.push(Attribute {
                name: String::from_utf8_lossy(&name).into_owned(),
                entries: vec![entry],
            }),
        }
    }
}

pub fn encode(message: &Message) -> Vec<u8> {
    let mut out = vec![message.version.0, message.version.1];
    out.extend_from_slice(&message.code.to_be_bytes());
    out.extend_from_slice(&message.request_id.to_be_bytes());
    for group in &message.groups {
        out.push(group.tag);
        for attribute in &group.attributes {
            for e in &attribute.entries {
                out.push(e.tag);
                out.extend_from_slice(&(e.name.len() as u16).to_be_bytes());
                out.extend_from_slice(&e.name);
                out.extend_from_slice(&(e.value.len() as u16).to_be_bytes());
                out.extend_from_slice(&e.value);
            }
        }
    }
    out.push(tag::END);
    out.extend_from_slice(&message.data);
    out
}

/// A response to the request starting `request`, of status `status` and no other attribute
/// than those every response has (RFC 8011, 4.1.4).
pub fn status_response(request: &[u8], status: u16) -> Vec<u8> {
    let version = match request.get(..2) {
        Some(&[1, 1]) => (1, 1),
        Some(&[1, 0]) => (1, 0),
        _ => (2, 0),
    };
    let request_id = request
        .get(4..8)
        .map_or(0, |id| u32::from_be_bytes(id.try_into().unwrap()));
    encode(&Message {
        version,
        code: status,
        request_id,
        groups: vec![Group {
            tag: tag::OPERATION,
            attributes: vec![
                Attribute::new(tag::CHARSET, "attributes-charset", b"utf-8"),
                Attribute::new(tag::LANGUAGE, "attributes-natural-language", b"en"),
            ],
        }],
        data: Vec::new(),
    })
}

/// server-error-service-unavailable (RFC 8011, B.1.5.3).
pub const SERVICE_UNAVAILABLE: u16 = 0x0502;

/// The guest's printer path (USB Print Interface Class IPP Protocol 1.0, 6.3).
pub const GUEST_PATH: &str = "/ipp/print";

/// An `ipp://` or `ipps://` URI: its scheme, authority and path (query included).
#[derive(Clone, Debug, PartialEq)]
pub struct Uri {
    pub scheme: String,
    pub authority: String,
    pub path: String,
}

impl Uri {
    /// The URI `text`, if it is an `ipp` or `ipps` one with an authority.
    pub fn parse(text: &str) -> Option<Self> {
        let (scheme, rest) = text.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "ipp" && scheme != "ipps" {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.is_empty() {
            return None;
        }
        Some(Self {
            scheme,
            authority: authority.to_owned(),
            path: path.to_owned(),
        })
    }

    /// What follows `prefix` in its path, if the path is `prefix` or under it.
    fn under<'a>(&'a self, prefix: &str) -> Option<&'a str> {
        let prefix = prefix.trim_end_matches('/');
        let rest = self.path.strip_prefix(prefix)?;
        (rest.is_empty() || rest.starts_with(['/', '?'])).then_some(rest)
    }
}

/// The two names of a printer: its real URI, and the host (the `Host` header's value) the
/// guest reaches it at.
pub struct Names<'a> {
    pub real: &'a Uri,
    pub host: &'a str,
}

impl Names<'_> {
    /// A URI of the guest's request, for the printer: under the guest's printer path, it goes
    /// under the real URI.
    fn to_real(&self, value: &[u8]) -> Option<Vec<u8>> {
        let uri = Uri::parse(std::str::from_utf8(value).ok()?)?;
        let rest = uri.under(GUEST_PATH)?;
        let base = self.real.path.trim_end_matches('/');
        let path = match format!("{base}{rest}") {
            path if path.is_empty() || path.starts_with('?') => format!("/{path}"),
            path => path,
        };
        Some(format!("{}://{}{path}", self.real.scheme, self.real.authority).into_bytes())
    }

    /// A URI of the printer's response, for the guest: under the real URI's path, at whatever
    /// address the printer gives (it may name itself by another), it goes under the guest's
    /// printer path, at the guest's host, in `ipp` (the USB link has no TLS).
    fn to_guest(&self, value: &[u8]) -> Option<Vec<u8>> {
        let uri = Uri::parse(std::str::from_utf8(value).ok()?)?;
        let rest = uri.under(&self.real.path)?;
        Some(format!("ipp://{}{GUEST_PATH}{rest}", self.host).into_bytes())
    }

    /// A URL of the printer's own files, for the guest: an `http` or `https` URL on the real
    /// URI's host (any port) goes at the guest's host, in `http` (the USB specification, 6.2):
    /// the guest's value and the file.
    fn file(&self, value: &[u8]) -> Option<(Vec<u8>, File)> {
        let url = std::str::from_utf8(value).ok()?;
        let (scheme, rest) = url.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if !host(authority).eq_ignore_ascii_case(host(&self.real.authority)) {
            return None;
        }
        let path = match path.split('#').next().unwrap_or_default() {
            path if path.starts_with('/') => path.to_owned(),
            path => format!("/{path}"),
        };
        Some((
            format!("http://{}{path}", self.host).into_bytes(),
            File {
                path,
                url: url.to_owned(),
            },
        ))
    }

    /// The guest's request, for the printer.
    pub fn request_to_real(&self, message: &mut Message) {
        rewrite(message, |v| self.to_real(v));
    }

    /// The printer's response, for the guest. The printer's URIs are one at the guest's: of
    /// `printer-uri-supported` and its parallel attributes (RFC 8011, 5.4.2 and 5.4.3, same
    /// cardinality), the first value stays, without TLS. The URLs of the printer's own files
    /// ([`FILES`]) go at the guest's host, and the files are returned, for the guest to fetch
    /// over the USB link; those elsewhere go: the guest reaches nothing but the printer.
    pub fn response_to_guest(&self, message: &mut Message) -> Vec<File> {
        rewrite(message, |v| self.to_guest(v));
        let mut files = Vec::new();
        for group in message.groups.iter_mut().filter(|g| g.tag == tag::PRINTER) {
            for attribute in group
                .attributes
                .iter_mut()
                .filter(|a| FILES.contains(&a.name.as_str()))
            {
                let strings = attribute.name == "printer-strings-uri";
                attribute.entries.retain_mut(|entry| {
                    if entry.tag != tag::URI {
                        return true;
                    }
                    match self.file(&entry.value) {
                        Some((value, file)) => {
                            entry.value = value;
                            files.push(file);
                            true
                        }
                        // "uri | no-value" (PWG 5100.13, 5.6.38): the printer has no strings
                        // for the guest.
                        None if strings => {
                            entry.tag = tag::NO_VALUE;
                            entry.value.clear();
                            true
                        }
                        None => false,
                    }
                });
                // The first value carries the name.
                if let Some(first) = attribute.entries.first_mut() {
                    first.name = attribute.name.as_bytes().to_vec();
                }
            }
            group.attributes.retain(|a| !a.entries.is_empty());
            let guest = format!("ipp://{}{GUEST_PATH}", self.host);
            let Some(supported) = group
                .attributes
                .iter_mut()
                .find(|a| a.name == "printer-uri-supported")
            else {
                continue;
            };
            // The value the guest reaches the printer at: one rewritten, or the guest's
            // printer URI in place of the first (the printer names itself elsewhere than the
            // client's URI: the guest still reaches it only over USB).
            let keep = supported
                .entries
                .iter()
                .position(|e| {
                    Uri::parse(&String::from_utf8_lossy(&e.value)).is_some_and(|u| {
                        u.scheme == "ipp"
                            && u.authority == self.host
                            && u.under(GUEST_PATH).is_some()
                    })
                })
                .unwrap_or_else(|| {
                    if let Some(first) = supported.entries.first_mut() {
                        first.value = guest.clone().into_bytes();
                    }
                    0
                });
            for attribute in &mut group.attributes {
                match attribute.name.as_str() {
                    "printer-uri-supported" | "uri-authentication-supported" => {
                        keep_only(attribute, keep)
                    }
                    "uri-security-supported" => {
                        keep_only(attribute, keep);
                        if let Some(first) = attribute.entries.first_mut() {
                            first.value = b"none".to_vec();
                        }
                    }
                    _ => {}
                }
            }
        }
        files
    }
}

/// The attributes whose URLs name files of the printer, that the guest fetches (PWG 5100.13:
/// `printer-icons`, 5.6.31, images on the printer; `printer-strings-uri`, 5.6.38, its message
/// catalog).
pub const FILES: [&str; 2] = ["printer-icons", "printer-strings-uri"];

/// A file of the printer: its path at the guest's host, and its real URL.
#[derive(Clone, Debug, PartialEq)]
pub struct File {
    pub path: String,
    pub url: String,
}

/// The host of an authority: without user information and port.
fn host(authority: &str) -> &str {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(host, |(ip, _)| ip),
        None => host.split(':').next().unwrap_or_default(),
    }
}

/// Keep the value at `index` of an attribute, or its first, under the attribute's name.
fn keep_only(attribute: &mut Attribute, index: usize) {
    if index < attribute.entries.len() {
        attribute.entries.swap(0, index);
    }
    attribute.entries.truncate(1);
    if let Some(first) = attribute.entries.first_mut() {
        first.name = attribute.name.as_bytes().to_vec();
    }
}

/// Rewrite each URI value `change` gives a new value for.
fn rewrite(message: &mut Message, change: impl Fn(&[u8]) -> Option<Vec<u8>>) {
    let entries = message
        .groups
        .iter_mut()
        .flat_map(|g| &mut g.attributes)
        .flat_map(|a| &mut a.entries);
    for entry in entries.filter(|e| e.tag == tag::URI) {
        if let Some(value) = change(&entry.value) {
            entry.value = value;
        }
    }
}

/// An IEEE 1284 device id without its serial number keys (SN, SERN, SERIALNUMBER): the guest
/// knows the printer by its own serial number.
pub fn device_id_without_serial(device_id: &str) -> String {
    device_id
        .split(';')
        .filter(|field| {
            let key = field.split(':').next().unwrap_or_default().trim();
            !field.trim().is_empty()
                && !["SN", "SERN", "SERIALNUMBER"]
                    .iter()
                    .any(|k| key.eq_ignore_ascii_case(k))
        })
        .map(|field| format!("{field};"))
        .collect()
}

/// The value of key `key` (or its long form) in an IEEE 1284 device id.
pub fn device_id_field(device_id: &str, keys: &[&str]) -> Option<String> {
    device_id.split(';').find_map(|field| {
        let (key, value) = field.split_once(':')?;
        keys.iter()
            .any(|k| key.trim().eq_ignore_ascii_case(k))
            .then(|| value.trim().to_owned())
            .filter(|v| !v.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(groups: Vec<Group>) -> Message {
        Message {
            version: (2, 0),
            code: 0x000B,
            request_id: 3,
            groups,
            data: b"%PDF".to_vec(),
        }
    }

    fn uri(name: &str, values: &[&str]) -> Attribute {
        let mut a = Attribute::new(tag::URI, name, values[0].as_bytes());
        for v in &values[1..] {
            a.entries.push(Entry {
                tag: tag::URI,
                name: Vec::new(),
                value: v.as_bytes().to_vec(),
            });
        }
        a
    }

    fn values(a: &Attribute) -> Vec<String> {
        a.entries
            .iter()
            .map(|e| String::from_utf8_lossy(&e.value).into_owned())
            .collect()
    }

    #[test]
    fn messages_go_back_as_they_came() {
        let m = message(vec![Group {
            tag: tag::OPERATION,
            attributes: vec![uri("printer-uri", &["ipp://localhost/ipp/print"])],
        }]);
        let bytes = encode(&m);
        assert_eq!(parse(&bytes).unwrap(), m);
        assert_eq!(operation_length(&bytes), Some(bytes.len() - 4));
        assert_eq!(operation_length(&bytes[..20]), None);
    }

    #[test]
    fn requests_name_the_real_printer() {
        let real = Uri::parse("ipps://HP9933DC.local:443/ipp/printer").unwrap();
        let names = Names {
            real: &real,
            host: "localhost:60000",
        };
        let mut m = message(vec![Group {
            tag: tag::OPERATION,
            attributes: vec![
                uri("printer-uri", &["ipp://localhost:60000/ipp/print"]),
                uri("job-uri", &["ipp://localhost/ipp/print/12"]),
                uri("printer-more-info", &["http://example.com/ipp/print"]),
                uri("other", &["ipp://localhost/ipp/printer"]),
            ],
        }]);
        names.request_to_real(&mut m);
        let got: Vec<Vec<String>> = m.groups[0].attributes.iter().map(values).collect();
        assert_eq!(
            got,
            [
                vec!["ipps://HP9933DC.local:443/ipp/printer"],
                vec!["ipps://HP9933DC.local:443/ipp/printer/12"],
                vec!["http://example.com/ipp/print"],
                vec!["ipp://localhost/ipp/printer"],
            ]
        );
    }

    #[test]
    fn responses_name_the_guest_s_printer() {
        let real = Uri::parse("ipp://HP9933DC.local:631/ipp/print").unwrap();
        let names = Names {
            real: &real,
            host: "localhost",
        };
        let keywords = |name: &str, v: &[&str]| {
            let mut a = Attribute::new(tag::KEYWORD, name, v[0].as_bytes());
            for v in &v[1..] {
                a.entries.push(Entry {
                    tag: tag::KEYWORD,
                    name: Vec::new(),
                    value: v.as_bytes().to_vec(),
                });
            }
            a
        };
        let mut m = message(vec![
            Group {
                tag: tag::PRINTER,
                attributes: vec![
                    uri(
                        "printer-uri-supported",
                        &[
                            "ipp://192.0.2.7/ipp/print",
                            "ipps://192.0.2.7:443/ipp/print",
                        ],
                    ),
                    keywords("uri-security-supported", &["none", "tls"]),
                    keywords("uri-authentication-supported", &["none", "none"]),
                    uri(
                        "printer-icons",
                        &[
                            "https://192.0.2.7/icon.png",
                            "https://hp9933dc.local:443/icon-128.png",
                        ],
                    ),
                    uri(
                        "printer-strings-uri",
                        &["http://HP9933DC.local/ipp/strings/fr.txt?v=2#top"],
                    ),
                ],
            },
            Group {
                tag: 0x02,
                attributes: vec![uri("job-uri", &["ipps://192.0.2.7:443/ipp/print/5"])],
            },
        ]);
        let files = names.response_to_guest(&mut m);
        let got: Vec<Vec<String>> = m
            .groups
            .iter()
            .flat_map(|g| &g.attributes)
            .map(values)
            .collect();
        assert_eq!(
            got,
            [
                vec!["ipp://localhost/ipp/print"],
                vec!["none"],
                vec!["none"],
                vec!["http://localhost/icon-128.png"],
                vec!["http://localhost/ipp/strings/fr.txt?v=2"],
                vec!["ipp://localhost/ipp/print/5"],
            ]
        );
        assert_eq!(
            m.groups[0].attributes[3].entries[0].name, b"printer-icons",
            "the first value left carries the name"
        );
        assert_eq!(
            files,
            [
                File {
                    path: "/icon-128.png".into(),
                    url: "https://hp9933dc.local:443/icon-128.png".into(),
                },
                File {
                    path: "/ipp/strings/fr.txt?v=2".into(),
                    url: "http://HP9933DC.local/ipp/strings/fr.txt?v=2#top".into(),
                },
            ]
        );
        assert_eq!(m.data, b"%PDF");
    }

    /// The guest is always given its own printer URI, the parallel values alike.
    #[test]
    fn the_guest_reaches_the_printer_over_usb_only() {
        let real = Uri::parse("ipp://printer.local:631/ipp/print").unwrap();
        let names = Names {
            real: &real,
            host: "localhost",
        };
        let keywords = |name: &str, v: [&str; 2]| {
            let mut a = Attribute::new(0x44, name, v[0].as_bytes());
            a.entries.push(Entry {
                tag: 0x44,
                name: Vec::new(),
                value: v[1].as_bytes().to_vec(),
            });
            a
        };
        let printer = |uris: [&str; 2]| {
            message(vec![Group {
                tag: tag::PRINTER,
                attributes: vec![
                    uri("printer-uri-supported", &uris),
                    keywords("uri-security-supported", ["tls", "none"]),
                    keywords("uri-authentication-supported", ["basic", "none"]),
                ],
            }])
        };
        let got = |m: &Message| -> Vec<Vec<String>> {
            m.groups[0].attributes.iter().map(values).collect()
        };

        // The second value is under the real URI: it is the one kept, with its parallels.
        let mut m = printer([
            "ipps://printer.local/ipp/printer",
            "ipp://printer.local:631/ipp/print",
        ]);
        names.response_to_guest(&mut m);
        assert_eq!(
            got(&m),
            [
                vec!["ipp://localhost/ipp/print"],
                vec!["none"],
                vec!["none"],
            ]
        );
        assert!(
            m.groups[0]
                .attributes
                .iter()
                .all(|a| a.entries[0].name == a.name.as_bytes())
        );

        // None is: the first one becomes the guest's.
        let mut m = printer([
            "ipps://printer.local/ipp/printer",
            "ipp://printer.local:631/ipp/other",
        ]);
        names.response_to_guest(&mut m);
        assert_eq!(
            got(&m),
            [
                vec!["ipp://localhost/ipp/print"],
                vec!["none"],
                vec!["basic"],
            ]
        );
    }

    /// Files elsewhere than on the printer: no icon, and no strings.
    #[test]
    fn files_elsewhere_go() {
        let real = Uri::parse("ipps://[2001:db8::7]:443/ipp/print").unwrap();
        let names = Names {
            real: &real,
            host: "localhost",
        };
        let mut m = message(vec![Group {
            tag: tag::PRINTER,
            attributes: vec![
                uri("printer-icons", &["https://cdn.example/icon.png"]),
                uri("printer-strings-uri", &["https://cdn.example/fr.txt"]),
                uri("printer-more-info", &["https://[2001:db8::7]/"]),
            ],
        }]);
        assert!(names.response_to_guest(&mut m).is_empty());
        let attributes = &m.groups[0].attributes;
        assert_eq!(attributes.len(), 2);
        assert_eq!(attributes[0].name, "printer-strings-uri");
        assert_eq!(attributes[0].entries[0].tag, tag::NO_VALUE);
        assert!(attributes[0].entries[0].value.is_empty());
        assert_eq!(values(&attributes[1]), ["https://[2001:db8::7]/"]);
        assert_eq!(host("user@[2001:db8::7]:443"), "2001:db8::7");
        assert_eq!(host("printer.local:631"), "printer.local");
    }

    #[test]
    fn a_printer_at_the_root() {
        let real = Uri::parse("ipp://printer").unwrap();
        let names = Names {
            real: &real,
            host: "localhost",
        };
        assert_eq!(
            names.to_real(b"ipp://localhost/ipp/print").unwrap(),
            b"ipp://printer/"
        );
        assert_eq!(
            names.to_real(b"ipp://localhost/ipp/print/3").unwrap(),
            b"ipp://printer/3"
        );
    }

    #[test]
    fn device_ids_lose_their_serial_number() {
        let id = "MFG:HP;MDL:OfficeJet Pro 9010 series;SN:TH12345;CMD:PCL,PWG;SERN:1;";
        assert_eq!(
            device_id_without_serial(id),
            "MFG:HP;MDL:OfficeJet Pro 9010 series;CMD:PCL,PWG;"
        );
        assert_eq!(
            device_id_field(id, &["MDL", "MODEL"]).as_deref(),
            Some("OfficeJet Pro 9010 series")
        );
        assert_eq!(device_id_field(id, &["DES"]), None);
    }

    #[test]
    fn a_status_response_answers_its_request() {
        let request = encode(&message(Vec::new()));
        let response = parse(&status_response(&request, SERVICE_UNAVAILABLE)).unwrap();
        assert_eq!(
            (response.version, response.code, response.request_id),
            ((2, 0), SERVICE_UNAVAILABLE, 3)
        );
    }
}
