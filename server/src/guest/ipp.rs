// SPDX-License-Identifier: MPL-2.0

//! IPP messages (RFC 8010, the encoding) as far as the relay of a client's printer needs them:
//! read and written back attribute by attribute, values left as bytes, so that the URIs naming
//! the printer can be rewritten between the guest's view of it and its real address. And the
//! eSCL root of its scanner, whose `Location` headers are rewritten the same way.

use std::collections::HashMap;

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

/// Where a message's first attribute or tag starts, after its version, code and id.
pub const ATTRIBUTES: usize = 8;

/// Where the end-of-attributes tag of the message starting `bytes` ends: the length of its
/// operation part, `None` while it is incomplete. `from` is where to look from, `ATTRIBUTES`
/// first, then where the last call left it: as more bytes come, what was read is not read again.
pub fn operation_length(bytes: &[u8], from: &mut usize) -> Option<usize> {
    loop {
        let mut at = *from;
        let t = *bytes.get(at)?;
        at += 1;
        if t == tag::END {
            return Some(at);
        }
        // A delimiter tag (RFC 8010, 3.5.1): 0x00 to 0x0F.
        if t >= 0x10 {
            // The name, then the value: each a length and its bytes.
            for _ in 0..2 {
                let length = bytes.get(at..at + 2)?;
                at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
            }
        }
        *from = at;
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

/// The message's bytes: an error if a name or a value is longer than its 16-bit length says
/// (RFC 8010, 3.1), as a rewritten one may be. Cut, it would shift all that follows.
pub fn encode(message: &Message) -> Result<Vec<u8>> {
    let mut out = vec![message.version.0, message.version.1];
    out.extend_from_slice(&message.code.to_be_bytes());
    out.extend_from_slice(&message.request_id.to_be_bytes());
    for group in &message.groups {
        out.push(group.tag);
        for attribute in &group.attributes {
            for e in &attribute.entries {
                out.push(e.tag);
                for field in [&e.name, &e.value] {
                    // Without the attribute's name: the guest's or the printer's own bytes, which
                    // could forge lines in the log.
                    let length = u16::try_from(field.len())
                        .with_context(|| format!("{} bytes in an IPP attribute", field.len()))?;
                    out.extend_from_slice(&length.to_be_bytes());
                    out.extend_from_slice(field);
                }
            }
        }
    }
    out.push(tag::END);
    out.extend_from_slice(&message.data);
    Ok(out)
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
    .expect("short names and values")
}

/// server-error-service-unavailable (RFC 8011, B.1.5.3).
pub const SERVICE_UNAVAILABLE: u16 = 0x0502;

/// The guest's printer path (USB Print Interface Class IPP Protocol 1.0, 6.3).
pub const GUEST_PATH: &str = "/ipp/print";

/// An `ipp://` or `ipps://` URI: its scheme, authority, path and query, without fragment.
#[derive(Clone, Debug, PartialEq)]
pub struct Uri {
    pub scheme: String,
    pub authority: String,
    pub path: String,
    /// With its `?`, or empty.
    pub query: String,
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
        let (authority, rest) = rest.split_at(end);
        if authority.is_empty() {
            return None;
        }
        let rest = rest.split('#').next().unwrap_or_default();
        let (path, query) = rest.split_at(rest.find('?').unwrap_or(rest.len()));
        Some(Self {
            scheme,
            authority: authority.to_owned(),
            path: path.to_owned(),
            query: query.to_owned(),
        })
    }

    /// What follows `prefix` in its path, if the path is `prefix` or under it.
    fn under<'a>(&'a self, prefix: &str) -> Option<&'a str> {
        let prefix = prefix.trim_end_matches('/');
        let rest = self.path.strip_prefix(prefix)?;
        (rest.is_empty() || rest.starts_with('/')).then_some(rest)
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
    /// under the real URI, with the real URI's query unless it has its own.
    fn to_real(&self, value: &[u8]) -> Option<Vec<u8>> {
        let uri = Uri::parse(std::str::from_utf8(value).ok()?)?;
        let rest = uri.under(GUEST_PATH)?;
        let base = self.real.path.trim_end_matches('/');
        let path = match format!("{base}{rest}") {
            path if path.is_empty() => "/".to_owned(),
            path => path,
        };
        let query = if uri.query.is_empty() {
            &self.real.query
        } else {
            &uri.query
        };
        Some(
            format!(
                "{}://{}{path}{query}",
                self.real.scheme, self.real.authority
            )
            .into_bytes(),
        )
    }

    /// A URI of the printer's response, for the guest: under the real URI's path, at whatever
    /// address the printer gives (it may name itself by another), it goes under the guest's
    /// printer path, at the guest's host, in `ipp` (the USB link has no TLS). The real URI's
    /// query goes ([`Names::to_real`] puts it back); another stays.
    fn to_guest(&self, value: &[u8]) -> Option<Vec<u8>> {
        let uri = Uri::parse(std::str::from_utf8(value).ok()?)?;
        let rest = uri.under(&self.real.path)?;
        let query = if uri.query == self.real.query {
            ""
        } else {
            &uri.query
        };
        Some(format!("ipp://{}{GUEST_PATH}{rest}{query}", self.host).into_bytes())
    }

    /// A URL of the printer's own files, for the guest: an `http` or `https` URL on the real
    /// URI's host (any port) goes at the guest's host, in `http` (the USB specification, 6.2),
    /// at the path `files` gives it: the guest's value, if the file is one the guest may fetch.
    fn file(&self, value: &[u8], files: &mut Files) -> Option<Vec<u8>> {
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
        let path = files.add(url, &path)?;
        Some(format!("http://{}{path}", self.host).into_bytes())
    }

    /// The guest's request, for the printer.
    pub fn request_to_real(&self, message: &mut Message) {
        rewrite(message, |v| self.to_real(v));
    }

    /// The printer's response, for the guest. The printer's URIs are one at the guest's: of
    /// `printer-uri-supported` and its parallel attributes (RFC 8011, 5.4.2 and 5.4.3, same
    /// cardinality), the first value stays, without TLS. The URLs of the printer's own files
    /// ([`FILES`]) go at the guest's host, the files into `files`, for the guest to fetch over
    /// the USB link; those elsewhere, or past what `files` takes, go: the guest reaches nothing
    /// but the printer.
    pub fn response_to_guest(&self, message: &mut Message, files: &mut Files) {
        rewrite(message, |v| self.to_guest(v));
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
                    match self.file(&entry.value, files) {
                        Some(value) => {
                            entry.value = value;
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
    }
}

/// The attributes whose URLs name files of the printer, that the guest fetches (PWG 5100.13:
/// `printer-icons`, 5.6.31, images on the printer; `printer-strings-uri`, 5.6.38, its message
/// catalog).
pub const FILES: [&str; 2] = ["printer-icons", "printer-strings-uri"];

/// The printer's files the guest may fetch: each real URL at one path of the guest's host, for
/// as long as the printer stays, whatever response named it.
#[derive(Debug, Default)]
pub struct Files {
    by_path: HashMap<String, String>,
    by_url: HashMap<String, String>,
}

impl Files {
    /// The files kept, at most: a printer's icons and strings take a few.
    pub const MAX: usize = 64;

    /// The path of the file at `url`, `path` there if no other file has it: none once
    /// [`Files::MAX`] files are kept.
    fn add(&mut self, url: &str, path: &str) -> Option<String> {
        if let Some(path) = self.by_url.get(url) {
            return Some(path.clone());
        }
        if self.by_url.len() >= Self::MAX {
            return None;
        }
        let mut chosen = path.to_owned();
        let mut n = 0;
        while self.by_path.contains_key(&chosen) {
            n += 1;
            chosen = format!("/qdw/{n}{path}");
        }
        self.by_path.insert(chosen.clone(), url.to_owned());
        self.by_url.insert(url.to_owned(), chosen.clone());
        Some(chosen)
    }

    /// The real URL of the file at `path`, if any.
    pub fn url(&self, path: &str) -> Option<&str> {
        self.by_path.get(path).map(String::as_str)
    }
}

/// The guest's eSCL root (Mopria eSCL): the scanner's resources under it.
pub const GUEST_ESCL: &str = "/eSCL";

/// What follows the guest's eSCL root in a request's path, query included, if the path is the
/// root or under it.
pub fn under_escl(target: &str) -> Option<&str> {
    let rest = target.strip_prefix(GUEST_ESCL)?;
    (rest.is_empty() || rest.starts_with(['/', '?'])).then_some(rest)
}

/// Whether `target`, what follows a root in a request, query included, may lead out of it: it
/// has a byte that no request target has (RFC 3986, 2), such as a tab or a line feed, which URL
/// parsers drop, or a `#`, where they end the path; or its path has a `.` or `..` segment, written so
/// or percent-encoded, which the client's HTTP library or the scanner would resolve. A `\\`
/// separates segments for some of them, and an encoded separator is one for some servers.
pub fn leaves_root(target: &str) -> bool {
    if target.bytes().any(|b| !b.is_ascii_graphic() || b == b'#') {
        return true;
    }
    let path = target.split('?').next().unwrap_or_default();
    let hex = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    let mut decoded = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&b, after)) = rest.split_first() {
        rest = after;
        match (b, after) {
            (b'%', [high, low, after @ ..]) if hex(*high).is_some() && hex(*low).is_some() => {
                decoded.push(hex(*high).unwrap_or(0) << 4 | hex(*low).unwrap_or(0));
                rest = after;
            }
            _ => decoded.push(b),
        }
    }
    decoded
        .split(|b| matches!(b, b'/' | b'\\'))
        .any(|segment| matches!(segment, b"." | b".."))
}

/// A scanner's eSCL root: an `http://` or `https://` URL, without query nor fragment.
#[derive(Clone, Debug, PartialEq)]
pub struct EsclRoot {
    pub scheme: String,
    pub authority: String,
    /// Without its trailing `/`: empty for a root at `/`.
    pub path: String,
}

impl EsclRoot {
    /// The root `text`, if it is an `http` or `https` URL with an authority, without query nor
    /// fragment.
    pub fn parse(text: &str) -> Option<Self> {
        let (scheme, rest) = text.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, rest) = rest.split_at(end);
        if authority.is_empty()
            || !rest.is_empty() && !rest.starts_with('/')
            || rest.contains(['?', '#'])
        {
            return None;
        }
        Some(Self {
            scheme,
            authority: authority.to_owned(),
            path: rest.trim_end_matches('/').to_owned(),
        })
    }

    /// A `Location` of the scanner's response, for the guest (the USB specification, 6.2): a
    /// URL under the root's path, absolute at whatever address the scanner gives (it may name
    /// itself by another) or path-absolute, goes under the guest's eSCL root at the guest's
    /// host, in `http` (the USB link has no TLS). Any other stays as it is: a relative
    /// reference resolves the same against the guest's request, whose path is the scanner's
    /// under another root.
    pub fn location_to_guest(&self, host: &str, location: &str) -> String {
        let reference = location.split('#').next().unwrap_or_default();
        let path = if reference.starts_with('/') && !reference.starts_with("//") {
            Some(reference)
        } else {
            reference.split_once("://").and_then(|(scheme, rest)| {
                let http =
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
                let at = rest.find(['/', '?']).unwrap_or(rest.len());
                (http && at > 0).then(|| &rest[at..])
            })
        };
        let rest = path.and_then(|path| {
            let rest = path.strip_prefix(&self.path)?;
            (rest.is_empty() || rest.starts_with(['/', '?'])).then_some(rest)
        });
        match rest {
            Some(rest) => format!("http://{host}{GUEST_ESCL}{rest}"),
            None => location.to_owned(),
        }
    }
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

    /// A value longer than its 16-bit length can say is refused, not cut.
    #[test]
    fn a_value_too_long_is_refused() {
        let with = |value: &[u8]| Message {
            version: (2, 0),
            code: 0,
            request_id: 1,
            groups: vec![Group {
                tag: tag::PRINTER,
                attributes: vec![Attribute::new(tag::URI, "printer-uri", value)],
            }],
            data: b"document".to_vec(),
        };
        let most = with(&vec![b'a'; 65_535]);
        assert_eq!(parse(&encode(&most).unwrap()).unwrap(), most);
        let error = encode(&with(&vec![b'a'; 65_536])).unwrap_err().to_string();
        assert_eq!(error, "65536 bytes in an IPP attribute");
    }

    #[test]
    fn messages_go_back_as_they_came() {
        let m = message(vec![Group {
            tag: tag::OPERATION,
            attributes: vec![uri("printer-uri", &["ipp://localhost/ipp/print"])],
        }]);
        let bytes = encode(&m).unwrap();
        assert_eq!(parse(&bytes).unwrap(), m);
        let whole = Some(bytes.len() - 4);
        assert_eq!(operation_length(&bytes, &mut ATTRIBUTES.clone()), whole);
        // Byte after byte, never back.
        let (mut from, mut last) = (ATTRIBUTES, ATTRIBUTES);
        for n in 0..bytes.len() - 4 {
            assert_eq!(operation_length(&bytes[..n], &mut from), None, "{n} bytes");
            assert!(from >= last);
            last = from;
        }
        assert!(last > ATTRIBUTES);
        assert_eq!(operation_length(&bytes, &mut from), whole);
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
        let mut files = Files::default();
        names.response_to_guest(&mut m, &mut files);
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
            files.url("/icon-128.png"),
            Some("https://hp9933dc.local:443/icon-128.png")
        );
        assert_eq!(
            files.url("/ipp/strings/fr.txt?v=2"),
            Some("http://HP9933DC.local/ipp/strings/fr.txt?v=2#top")
        );
        assert_eq!(files.by_url.len(), 2);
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
        names.response_to_guest(&mut m, &mut Files::default());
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
        names.response_to_guest(&mut m, &mut Files::default());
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
        let mut files = Files::default();
        names.response_to_guest(&mut m, &mut files);
        assert!(files.by_url.is_empty());
        let attributes = &m.groups[0].attributes;
        assert_eq!(attributes.len(), 2);
        assert_eq!(attributes[0].name, "printer-strings-uri");
        assert_eq!(attributes[0].entries[0].tag, tag::NO_VALUE);
        assert!(attributes[0].entries[0].value.is_empty());
        assert_eq!(values(&attributes[1]), ["https://[2001:db8::7]/"]);
        assert_eq!(host("user@[2001:db8::7]:443"), "2001:db8::7");
        assert_eq!(host("printer.local:631"), "printer.local");
    }

    /// Distinct URLs at the same path get distinct paths, the same URL always its own; past
    /// the most kept, an icon goes and the strings are no-value.
    #[test]
    fn each_file_has_its_path() {
        let real = Uri::parse("ipp://printer.local/ipp/print").unwrap();
        let names = Names {
            real: &real,
            host: "localhost",
        };
        let response = || {
            message(vec![Group {
                tag: tag::PRINTER,
                attributes: vec![uri(
                    "printer-icons",
                    &[
                        "http://printer.local/icon.png",
                        "https://printer.local:8443/icon.png",
                    ],
                )],
            }])
        };
        let mut files = Files::default();
        for _ in 0..2 {
            let mut m = response();
            names.response_to_guest(&mut m, &mut files);
            assert_eq!(
                values(&m.groups[0].attributes[0]),
                [
                    "http://localhost/icon.png",
                    "http://localhost/qdw/1/icon.png"
                ]
            );
        }
        assert_eq!(
            files.url("/qdw/1/icon.png"),
            Some("https://printer.local:8443/icon.png")
        );

        for n in files.by_url.len()..Files::MAX {
            files.add(&format!("http://printer.local/{n}"), "/x");
        }
        let mut m = message(vec![Group {
            tag: tag::PRINTER,
            attributes: vec![
                uri(
                    "printer-icons",
                    &[
                        "http://printer.local/icon.png",
                        "http://printer.local/new.png",
                    ],
                ),
                uri("printer-strings-uri", &["http://printer.local/en.txt"]),
            ],
        }]);
        names.response_to_guest(&mut m, &mut files);
        let attributes = &m.groups[0].attributes;
        assert_eq!(values(&attributes[0]), ["http://localhost/icon.png"]);
        assert_eq!(attributes[1].entries[0].tag, tag::NO_VALUE);
        assert_eq!(files.by_url.len(), Files::MAX);
    }

    /// The query of the printer's URI stays its own: the guest's URIs have none.
    #[test]
    fn a_printer_with_a_query() {
        let real = Uri::parse("ipps://printer.local/ipp/print?queue=a#x").unwrap();
        assert_eq!(
            (real.path.as_str(), real.query.as_str()),
            ("/ipp/print", "?queue=a")
        );
        let names = Names {
            real: &real,
            host: "localhost",
        };
        assert_eq!(
            names.to_real(b"ipp://localhost/ipp/print").unwrap(),
            b"ipps://printer.local/ipp/print?queue=a"
        );
        assert_eq!(
            names.to_real(b"ipp://localhost/ipp/print/job/3").unwrap(),
            b"ipps://printer.local/ipp/print/job/3?queue=a"
        );
        assert_eq!(
            names
                .to_guest(b"ipps://printer.local/ipp/print/job/3?queue=a")
                .unwrap(),
            b"ipp://localhost/ipp/print/job/3"
        );
        assert_eq!(
            names
                .to_guest(b"ipps://printer.local/ipp/print?other")
                .unwrap(),
            b"ipp://localhost/ipp/print?other"
        );
        assert_eq!(names.to_guest(b"ipps://printer.local/ipp/printer"), None);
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
    fn escl_roots() {
        let root = EsclRoot::parse("HTTP://192.168.1.78:80/eSCL/").unwrap();
        assert_eq!(
            (
                root.scheme.as_str(),
                root.authority.as_str(),
                root.path.as_str()
            ),
            ("http", "192.168.1.78:80", "/eSCL")
        );
        assert_eq!(EsclRoot::parse("https://scanner").unwrap().path, "");
        assert_eq!(EsclRoot::parse("ipp://scanner/eSCL"), None);
        assert_eq!(EsclRoot::parse("http:///eSCL"), None);
        assert_eq!(EsclRoot::parse("http://scanner?eSCL"), None);
        assert_eq!(EsclRoot::parse("http://scanner/scan/eSCL#device"), None);
        assert_eq!(EsclRoot::parse("http://scanner/eSCL?x=1"), None);
    }

    #[test]
    fn escl_targets() {
        assert_eq!(under_escl("/eSCL/ScanJobs"), Some("/ScanJobs"));
        assert_eq!(under_escl("/eSCL"), Some(""));
        assert_eq!(under_escl("/eSCL?x=1"), Some("?x=1"));
        assert_eq!(under_escl("/eSCLx"), None);
        assert_eq!(under_escl("/escl/ScanJobs"), None);
    }

    #[test]
    fn paths_out_of_a_root() {
        for path in [
            "/..",
            "/../admin",
            "/ScanJobs/../../admin",
            "/./ScanJobs",
            "/%2e%2E/admin",
            "/.%2e/admin",
            "/x/..%2f..%2Fadmin",
            "/..\\admin",
            "/x%5c..%5cadmin",
            "/..#x",
            "/.\t./admin",
            "/.\n./admin",
            "/.\r./admin",
            "/ScanJobs?x=\n1",
            "/caf\u{e9}",
        ] {
            assert!(leaves_root(path), "{path}");
        }
        for path in [
            "",
            "/",
            "/ScanJobs/a1/NextDocument",
            "/a..b/...",
            "/50%",
            "/%zz/%2",
            "/%252e%252e/x",
            "/ScannerStatus?x=/../y",
        ] {
            assert!(!leaves_root(path), "{path}");
        }
    }

    #[test]
    fn locations_name_the_guest_s_scanner() {
        let root = EsclRoot::parse("https://scanner.local:443/eSCL").unwrap();
        let guest = |location| root.location_to_guest("localhost:60000", location);
        // As the HP measured writes it, and at another name of the scanner.
        assert_eq!(
            guest("http://192.168.1.78:80/eSCL/ScanJobs/a1b2"),
            "http://localhost:60000/eSCL/ScanJobs/a1b2"
        );
        assert_eq!(
            guest("https://scanner.local/eSCL/ScanJobs/a1b2#x"),
            "http://localhost:60000/eSCL/ScanJobs/a1b2"
        );
        assert_eq!(
            guest("/eSCL/ScanJobs/a1b2"),
            "http://localhost:60000/eSCL/ScanJobs/a1b2"
        );
        // Elsewhere, or relative: as it is.
        assert_eq!(
            guest("http://scanner.local/other/1"),
            "http://scanner.local/other/1"
        );
        assert_eq!(guest("/eSCLx/1"), "/eSCLx/1");
        assert_eq!(guest("ScanJobs/a1b2"), "ScanJobs/a1b2");
        assert_eq!(guest("//scanner.local/eSCL/1"), "//scanner.local/eSCL/1");
        // A root under another path, and one at /.
        let root = EsclRoot::parse("http://scanner/scan/eSCL").unwrap();
        assert_eq!(
            root.location_to_guest("localhost", "/scan/eSCL/ScanJobs/1"),
            "http://localhost/eSCL/ScanJobs/1"
        );
        let root = EsclRoot::parse("http://scanner/").unwrap();
        assert_eq!(
            root.location_to_guest("localhost", "http://scanner/ScanJobs/1"),
            "http://localhost/eSCL/ScanJobs/1"
        );
    }

    #[test]
    fn a_status_response_answers_its_request() {
        let request = encode(&message(Vec::new())).unwrap();
        let response = parse(&status_response(&request, SERVICE_UNAVAILABLE)).unwrap();
        assert_eq!(
            (response.version, response.code, response.request_id),
            ((2, 0), SERVICE_UNAVAILABLE, 3)
        );
    }
}
