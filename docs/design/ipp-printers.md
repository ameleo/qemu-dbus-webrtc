# IPP printers

This document defines how a client's printers reach the guest without an agent: the server
shows each one in the VM as an IPP-over-USB printer, and relays the guest's IPP requests to
the real printer through the client.

Status: the `ipp` data channel ([qdw.proto](../../crates/protocol/proto/qdw.proto)) and the
server side ([server/src/guest/ippusb.rs](../../server/src/guest/ippusb.rs)) are implemented,
and validated end to end with the native client and real printers (see
[Measurements](#measurements)); the web page does not offer printers. It replaced the
`printer` data channel, which sent OXPS jobs to a virtual printer of the guest agent.

## Overview

```
 client host                        qemu-dbus-webrtc                       guest
┌───────────────┐  data channel   ┌──────────────────┐  usb-redir slot  ┌───────────────────┐
│ native client │◄───── "ipp" ───►│ server: USB IPP  │◄────────────────►│ IPP class driver  │
│  IPP relay    │                 │ printer, rewrites│  bulk = HTTP/1.1 │ ipp-usb + CUPS    │
└──────┬────────┘                 │ URIs             │                  └───────────────────┘
       │ HTTP POST application/ipp└──────────────────┘
       ▼
   network printer (ipp:// or ipps://)
```

- The **client** finds the printers on its network, lets the user choose which ones go to the
  session, and relays the IPP requests it receives to them, byte for byte.
- The **server** plays one USB printer per chosen printer, in one of the VM's usb-redir slots:
  descriptors, USB printer class requests, HTTP/1.1 over the bulk endpoints. It rewrites the
  URIs that name the printer, and relays everything else unchanged.
- The **guest** sees a USB printer whose IPP attributes are the real printer's. It installs it
  with its own driverless support: Windows' Microsoft IPP Class Driver (Windows 10 21H2 and
  later), Linux's ipp-usb with CUPS, macOS. No agent, no driver to ship.

Because the guest sees the real printer's identity (IEEE 1284 device id, attributes), Windows
associates the manufacturer's Print Support App with it from the Microsoft Store, as for the
same printer plugged in by USB. Jobs reach the printer in a format the guest chose among those
the printer lists (PCL, PWG raster, URF, PDF…), untouched by the server or the client.

## The guest side: an IPP-over-USB printer

What the server plays, after the USB Print Interface Class IPP Protocol Specification 1.0
(USB-IF, December 19, 2012):

- Device descriptor of class 0, vendor 0x46F4 (QEMU's), product 0x0101. The serial number
  string is derived from the printer's `printer-uuid`, so that the guest finds the same printer
  in a later session; without a uuid, the device has no serial number, and the guest knows it
  by the port it is on.
- One configuration with two interfaces of class 7 (printer), subclass 1, protocol 4 (IPP
  over USB), each at alternate 0 with one bulk OUT and one bulk IN endpoint (3.2: at least two
  interfaces, all functionally equal).
- The Device Info class-specific descriptor (4.3, type 0x21), with the Print capability only:
  not "Any HTTP/1.1 over USB" (6.1), so the server serves `/ipp/print` (6.3) and the files
  the printer names (below), and answers 404 to any other path; there is no `/icon.png`
  (6.5).
- The USB printer class requests (Universal Serial Bus Device Class Definition for Printing
  Devices 1.1): GET_DEVICE_ID answers the printer's IEEE 1284 device id, without its serial
  number keys; GET_PORT_STATUS answers "selected, no error, paper not empty"; SOFT_RESET.
- HTTP/1.1 on each interface's bulk endpoints: requests with Content-Length or chunked bodies,
  `Expect: 100-continue`, and 505 to an HTTP/1.0 request (6.1). The `Server` header of each
  reply is the request's `Host` (6.2). A response goes as soon as it is known, before the end
  of the request's body if the printer answers early; the rest of the body is then dropped.
- Framing follows RFC 9112, 6.3: a request with both Content-Length and Transfer-Encoding,
  an invalid or conflicting Content-Length, chunked missing or not last, a malformed chunk
  size or a missing CRLF after a chunk is answered 400 with `Connection: close`. A USB link
  cannot close, so the server then drops what the guest writes on that interface until the
  guest resets it (SOFT_RESET, SET_INTERFACE or a device reset). Another transfer coding
  before chunked is answered 501 (6.1), the body read through. Heads and trailer sections are
  bounded to 64 KiB, chunk-size lines to 4 KiB.

The guest names the printer `ipp://localhost/ipp/print` (6.4), or with whatever host and port
its `Host` header carries (6.2). The server writes the URIs under the printer's URI in that
form in each response (`printer-uri-supported`, `job-uri`, `job-printer-uri`…), and the real
ones in each request (`printer-uri`, `job-uri`).

The printer's own files are fetched through the USB link: the `http`/`https` URLs of
`printer-icons` (PWG 5100.13, 5.6.31) and `printer-strings-uri` (5.6.38) on the real URI's
host become `http://<Host>/<path>` (6.2: self-referencing URLs use the Host value), and a GET
on such a path becomes an `IppFetch` exchange. Each real URL keeps one path for as long as
the printer stays; two URLs with the same path (another port or scheme) get distinct paths,
the second under `/qdw/<n>`. At most 64 files are kept: past them, as for those on another
host, `printer-icons` values go and `printer-strings-uri` becomes no-value: the guest reaches
nothing but the printer. Windows fetches the strings file before showing the printer's preferences, and its
Print Support App waited on it while it was answered 404. Other URIs (`printer-more-info`,
`printer-supply-info-uri`) pass unchanged.

## The `ipp` data channel

Both ways, reliable and ordered; one `IppMessage` per data channel message. Messages larger
than `MAX_CHUNK` go in `IppFragment` pieces (`qdw_protocol::fragment` does both sides). The
comments in [qdw.proto](../../crates/protocol/proto/qdw.proto) are the reference; this is the
sequence.

### Printers

```
client                                   server
  │── IppPrinterAnnounce{id, uri, ...} ──►│  takes a free usb-redir slot, plugs the printer
  │◄──────── IppPrinterAdded{id, ""} ─────│
  ...
  │── IppPrinterRemove{id} ──────────────►│  unplugs it
```

- The id is the client's, unique in the connection.
- `IppPrinterAdded` with an error: no free usb-redir slot, the connection is a shadow one, or
  the announcement is invalid. Later, the same message with an error when the printer is gone
  on the server's side (the VM stopped).
- A printer takes one usb-redir slot, as a USB device or a camera does; the
  `SessionDescription`'s `usb_slots` says how many the VM has. Which printers to use within
  that limit is the client's (the user's) choice.
- The printers leave the guest with the connection.

### Exchanges

One exchange per HTTP request the guest sends on `/ipp/print`. The guest may run several at
once (one per USB interface): the client must handle them concurrently.

```
client                                    server
  │◄─ IppRequest{exchange, printer_id, ────│  the guest's request, URIs rewritten
  │     operation, document: true}         │
  │◄─ IppRequestData{exchange, data} ──────│  the document, up to IPP_WINDOW unacknowledged
  │── IppAck{exchange, bytes} ────────────►│
  │◄─ IppRequestEnd{exchange} ─────────────│
  │── IppResponse{exchange, 200, body} ───►│  URIs rewritten, given to the guest
```

- Without a document (`document: false`), no `IppRequestData` nor `IppRequestEnd` follows.
- The response may come before the document's end: an IPP printer may answer before it has
  read the whole request (RFC 8010, section 4). The client then stops sending the document to
  the printer and drops the pieces still coming.
- A fetch: `IppFetch{exchange, printer_id, uri}`, a GET of the printer's URL; the client
  answers `IppResponse` with the status, the body and its `content_type`, whatever the status.
- `IppAbort` ends an exchange without a response: from the server when the guest went away,
  from the client when the printer stopped answering. The server gives the guest an IPP
  `server-error-service-unavailable` response if it was waiting for one.
- Flow control: the server keeps at most `IPP_WINDOW` (1 MiB) of a document unacknowledged.
  The client acknowledges what it has written to the printer, so a slow printer slows the
  guest down instead of filling memory: the guest's bulk OUT transfers complete only as they
  are read, and past 32 MiB of them waiting the server stops reading the device's usb-redir
  stream, so that the rest waits in QEMU, as a USB device answers NAK.
- A printer's requests, fetches and document pieces that the data channel has not taken yet
  hold at most 4 MiB, whatever the guest does (an exchange it resets leaves its pieces queued):
  past that, the server reads the guest no further until the channel takes them, as for USB
  devices. Its responses the guest has not read hold at most 1 MiB and one response per
  interface: past that, the server takes no next request until the guest reads them.
- Sizes: an operation over 4 MiB less 64 KiB, once rewritten, is answered
  `client-error-request-entity-too-large` by the server; document pieces are cut so that each
  `IppRequestData` fits in one data channel message.

## Client duties

- **Discovery.** DNS-SD browsing of `_ipp._tcp` and `_ipps._tcp` (the client is the one on the
  printers' network); printers the user types in are fine too. The printer URI is built from
  the service's host and port and its TXT record's `rp` key.
- **Identity.** Before announcing a printer, a Get-Printer-Attributes request for
  `printer-device-id`, `printer-uuid` and `printer-name` (or `printer-make-and-model`). A
  printer without `printer-device-id` cannot be shown as a USB printer: the guest's IPP class
  driver needs its make and model.
- **Choice.** The user picks the printers to send to the session, within `usb_slots`.
- **Relay.** For each `IppRequest`: an HTTP/1.1 POST to the printer URI's path, Content-Type
  `application/ipp` (RFC 8010, section 4), body = `operation` then the document pieces, sent
  chunked when there is a document (printers must accept chunked requests, same section).
  TLS for `ipps://` URIs. The response's status and body go back in `IppResponse`, untouched.
  For each `IppFetch`: an HTTP/1.1 GET of `uri`, with the same TLS trust of the printer; the
  status, body and Content-Type go back in `IppResponse`.
- The client parses no IPP: the server does the rewriting.

## Server duties

- Plays the USB printer (see above) on a usb-redir slot, one per announced printer.
- Parses each guest HTTP request, checks the path, and turns it into an exchange.
- Rewrites the URIs under the printer's URI both ways in the IPP attributes (the printer's
  and its jobs'); everything else, including the document, passes unchanged.
- Refuses the channel's printers to shadow connections, as it does cameras and USB devices.

## Measurements

With the native client, relaying to real printers on the client's network:

- **Windows 11 guest**, HP printer: the queue is created on the Microsoft IPP Class Driver, the
  strings file is fetched through the USB link (200), and a test page prints:
  Validate-Job, Create-Job, Send-Document, then Get-Job-Attributes until the job completes.
- **Fedora guest**, HP and Sharp printers: ipp-usb and CUPS add both, and fetch their strings
  files through the USB link (200).

Earlier, a mock-up (branch `ipp-usb-mock`, not merged): the server played a USB IPP printer answering a
real HP OfficeJet Pro 9010's saved Get-Printer-Attributes response, and wrote the jobs to
files.

- **Fedora guest**: lsusb shows the printer as "HP OfficeJet Pro 9010 series"; ipp-usb
  publishes it on DNS-SD with the HP identity; CUPS creates a driverless queue. Test page:
  Validate-Job, Create-Job, Send-Document in `image/urf` with gzip compression. ipp-usb also
  probes `/ipp/faxout` and `/eSCL`; their 404 is harmless.
- **Windows 11 guest**: the queue is created automatically on the Microsoft IPP Class Driver,
  port USB001. Its hardware ids (`PSA_HPHP_OfficeJet_Pro_95A6B`, `1284_CID_MS_IPP`…) come from
  the device id's MFG and MDL, not from the USB vendor and product. The Store installed HP's
  Print Support App on its own. Test page: Validate-Job, Create-Job, Send-Document in
  `application/vnd.hp-PCL` with gzip compression, produced by HP's app: printer-ready data to
  relay as is.
- Windows asks for the 0x21 descriptor with GET_DESCRIPTOR; the mock-up did not answer it and
  nothing broke. The server will answer it.

UNTESTED: a test page from a Linux guest through the relay; `ipps://` printers; several exchanges at once; Windows Server guests (no Print Support App from the
Store there; the IPP class driver alone prints).

## Scanning (eSCL)

Status: design. A mock-up measured the guest side (see its measurements below); the channel
messages, the client and the server are not implemented.

A multifunction printer's scanner reaches the guest on the same USB printer, in the same
usb-redir slot: no slot more. The USB Print Interface Class IPP Protocol Specification 1.0
gives the device a Scan capability (bit 2 of `wBasicCapabilities`, 4.3) and leaves the scan
protocol to "IPP or other HTTP based protocols" (3). The protocol guests use is eSCL
(Mopria), under `/eSCL`: Microsoft names it the only scan protocol over IPP over USB
("only eSCL for Scan", in its end of servicing plan for third-party printer drivers), and
Linux's ipp-usb probes `/eSCL` on an IPP-over-USB printer (measured with the mock-up above).

### The guest side

- The Device Info descriptor sets Scan (bit 2) besides Print, for a printer the client
  announced with a scanner only. "Any HTTP/1.1 over USB" (bit 5) stays off: the device serves
  `/ipp/print`, the printer's files, and `/eSCL` and below; any other path is answered 404.
- Three IPP-over-USB interfaces instead of two when the printer has a scanner: a device with
  several functions SHOULD have one interface more than functions (3), so that a long scan
  does not hold the guest's print and status requests.
- Each HTTP request under `/eSCL` becomes an exchange, whatever its method (eSCL uses GET,
  POST, PUT and DELETE): its method, path and query, Content-Type and body go to the client,
  which sends them to the scanner.
- Self-referencing absolute URLs use the request's Host (6.2). A scan job's `Location`
  (`201 Created` to `POST /eSCL/ScanJobs`) names the job at the scanner's address: the server
  rewrites a URL under the scanner's eSCL root to `http://<Host>/eSCL/...`; the guest fetches
  the job's pages by that URL. The XML bodies pass unchanged: the HP measured names its jobs
  by path (`/eSCL/ScanJobs/...`) there; a scanner that writes absolute URLs in them would need
  the same rewriting (UNTESTED, none at hand).
- A page comes as the response to `GET /eSCL/ScanJobs/<job>/NextDocument`, once scanned (9 s
  for the measured page); 404 there ends the job. A page is large: an A4 page at 300 dpi in
  RGB is about 26 MB uncompressed (`application/octet-stream`), a few MB in JPEG; a PDF from
  the document feeder holds every page. It goes to the guest as the client receives it, with
  the scanner's Content-Length when it gave one, chunked otherwise.

### The channel

`IppPrinterAnnounce` gains the scanner's eSCL root, a URL (`http://` or `https://`, host,
port, and the `rs` key of its DNS-SD record, `eSCL` by default); empty: no scanner. An
exchange under `/eSCL`:

```
client                                       server
  │◄─ IppHttpRequest{exchange, printer_id, ────│  method, path under the eSCL root, query,
  │     method, path, content_type, body: true}│  Content-Type
  │◄─ IppRequestData{exchange, data} ──────────│  the body, if any (IPP_WINDOW, IppAck)
  │◄─ IppRequestEnd{exchange} ─────────────────│
  │── IppResponseHead{exchange, status, ──────►│  the scanner's status, Content-Type,
  │     content_type, location, length}        │  Location, Content-Length if known
  │── IppResponseData{exchange, data} ────────►│  the body, in pieces
  │◄─ IppResponseAck{exchange, bytes} ─────────│  what the guest read
  │── IppResponseEnd{exchange} ───────────────►│
```

- The response streams, unlike `IppResponse`, which holds a whole body of at most
  `MAX_IPP_MESSAGE`: the client keeps at most a window of a response unacknowledged, and the
  server acknowledges what the guest has read from the USB link, so a slow guest slows the
  client's reading of the scanner instead of filling memory.
- `IppAbort` ends an exchange either way, as for IPP: the guest reset its interface, the
  scanner stopped answering. The server answers the guest 503 if it was waiting for the
  response head.
- No time limit on the server's side: the scanner answers `NextDocument` once the page is
  scanned. The client's limit, if any, must allow a slow feeder.

### The client

- **Discovery.** DNS-SD browsing of `_uscan._tcp` and `_uscans._tcp`; a scanner is the
  printer's when its UUID TXT key matches the printer's `printer-uuid`, or failing that when
  it is on the same host (the TXT keys to check against the Mopria eSCL specification).
- **Choice.** The scanner comes with its printer, in the same choice, as a multifunction
  printer plugged in by USB brings both: the client shows such a device as a printer and
  scanner, so that the user knows what goes to the session. Once there, the guest may start
  a scan whenever it likes, of whatever lies on the glass or in the feeder; a deployment that
  wants no scanning in its sessions sets it by policy, not each user.
- **Relay.** For each `IppHttpRequest`: an HTTP/1.1 request to the eSCL root joined with the
  path, with the method, Content-Type and body; TLS for an `https://` root, with the trust of
  the printer. The response's status, Content-Type, Location and body go back as they come.

### Measurements

A mock-up (branch `escl-mock`, not pushed): the server played the HP OfficeJet Pro 9010 of the
mock-up above with the Scan capability, and relayed `/eSCL` and below to the real printer on
the host's network.

- The HP answers eSCL 2.63 over HTTP and HTTPS: platen and feeder, 75 to 600 dpi (1200 on the
  platen), black and white, grayscale and RGB, JPEG, PDF and raw.
- **Windows 11 guest** (build 26100): with the Scan capability, Windows asks
  `/eSCL/ScannerStatus` and `/eSCL/ScannerCapabilities` and creates an imaging device
  `SWD\ESCLUSB\{...}` named after the printer, on the inbox **Microsoft eSCL Class Driver**
  (`escl.inf`), next to the print queue on the IPP Class Driver: no Store, no manufacturer
  driver. WIA lists it as a scanner. A scan from the guest: `POST /eSCL/ScanJobs` (843 bytes
  of settings), `201 Created` with the rewritten `Location`, `GET .../NextDocument` answered
  `image/jpeg` (16 KB) after 9 s, then 404, the end of the job. The page reached the guest.

UNTESTED: a Linux guest (ipp-usb publishing the scanner, sane-airscan); a large page; the
document feeder; an `https://` eSCL root; three interfaces; a scanner without a printer
(eSCL alone, no IPP).

## Limits

- Printers without IPP (older network printers, printers plugged into the client by USB) are
  not covered. A printer plugged into the client by USB that speaks IPP over USB can be passed
  through as a USB device instead (usb-redir).
- Printers that ask for credentials are not supported: the printer's 401 reaches the guest
  without its headers, so without the `WWW-Authenticate` challenge the guest would answer.
  Carrying the challenge (and the guest's `Authorization` back) would need headers in the
  channel's messages; no printer asking for credentials was at hand to test it.
- Job URIs are reachable only under the printer's URI. A printer that names its jobs
  elsewhere (`job-uri` outside its own path, e.g. `ipp://printer/jobs/3` for a printer at
  `ipp://printer/ipp/print`) gives the guest a `job-uri` it cannot reach over the USB link.
  The guest still reaches the job by `printer-uri` and `job-id`, which clients SHOULD send in
  job operations (RFC 8011, 4.1.5); `job-uri` is the alternative target.
- The printer's web pages (`printer-more-info`) keep the printer's network address: the guest
  reaches them only if it is on the printer's network. Its files on another host than the one
  the client reaches it at (a printer naming itself by another name) are not offered.
- A guest can send IPP requests, any operation, to each printer the client announces: the
  client announces only those the user chose.
- Scanning is designed ([Scanning](#scanning-escl)) and not implemented yet. Faxing
  (`/ipp/faxout`) is not relayed.
