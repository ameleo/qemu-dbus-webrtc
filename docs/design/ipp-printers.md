# IPP printers

This document defines how a client's printers, and their scanners, reach the guest without
an agent: the server shows each one in the VM as an IPP-over-USB printer, and relays the
guest's IPP and eSCL requests to the real printer through the client.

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
  over USB), three for a printer with a scanner, one more than its functions; each at
  alternate 0 with one bulk OUT and one bulk IN endpoint (3.2: at least two interfaces, all
  functionally equal).
- The Device Info class-specific descriptor (4.3, type 0x21), with the Print capability, and
  Scan for a printer with a scanner: not "Any HTTP/1.1 over USB" (6.1), so the server serves
  `/ipp/print` (6.3), the files the printer names (below) and, with a scanner, `/eSCL`; it
  answers 404 to any other path; there is no `/icon.png` (6.5).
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

The scanner, when there is one, is at `/eSCL` (Mopria eSCL). The server relays `GET`, `POST`,
`PUT` and `DELETE` there and answers 501 to other methods, and 404 to a target that could lead
out of that root (a dot segment, plain or percent-encoded, or a character no target has). A response's body goes to the guest
with its Content-Length, chunked without one, with none for a 204 or a 304; a status outside
200 to 599 becomes 502. A `Location` under the scanner's eSCL root becomes
`http://<Host>/eSCL/...` (6.2): Windows follows it to fetch the pages of a job. Header values
with control characters are dropped.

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
  `client-error-request-entity-too-large` by the server, and one with a value over 65,535 bytes,
  once rewritten, `client-error-request-value-too-long`; a response with such a value becomes
  `server-error-service-unavailable`; document pieces are cut so that each
  `IppRequestData` fits in one data channel message.

### Scans

One exchange per HTTP request the guest sends under `/eSCL`, for a printer announced with its
scanner's eSCL root (`IppPrinterAnnounce.escl`). Unlike IPP, the response is streamed: a page
is tens of MB raw.

```
client                                        server
  │◄─ IppHttpRequest{exchange, printer_id, ─────│  the guest's request, the path under /eSCL
  │     method, path, query, body: true}        │
  │◄─ IppRequestData / IppRequestEnd ───────────│  its body, acknowledged with IppAck
  │── IppResponseHead{exchange, status, ...} ──►│  the scanner's head, Location as it wrote it
  │── IppResponseData{exchange, data} ─────────►│  the body, up to IPP_WINDOW unacknowledged
  │◄─ IppResponseAck{exchange, bytes} ──────────│  what the guest has read
  │── IppResponseEnd{exchange} ────────────────►│
```

- `IppResponseHead.length` is the scanner's Content-Length if it gave one: the client then
  sends exactly that many bytes. A response that goes past its length or the window, or ends
  short of its length, is cut: the guest resets the interface.
- The scanner answers a page's request once the page is scanned: no time limit on the
  server's side. `IppAbort` ends an exchange early either way; before the head, the guest gets
  503 Service Unavailable.
- As for IPP, the head may come before the request's body is sent whole: the server sends no
  more of it.

## Client duties

- **Discovery.** DNS-SD browsing of `_ipp._tcp` and `_ipps._tcp` (the client is the one on the
  printers' network); printers the user types in are fine too. The printer URI is built from
  the service's host and port and its TXT record's `rp` key. A printer's scanner is its
  `_uscan._tcp` or `_uscans._tcp` service, the eSCL root built likewise (`rs` key, `eSCL` when
  absent). An `https://` root works only if the client trusts the scanner's certificate; a
  printer's own certificate is often self-signed, where the `_uscan._tcp` (HTTP) root does.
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
  For each `IppHttpRequest`: the method to the eSCL root joined with the path and query, the
  body chunked or with its length, and the response streamed back as above.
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
- **Windows 11 guest**, HP printer with its scanner: Windows adds the scanner on the Microsoft
  eSCL Class Driver, and a scan goes through: `POST /eSCL/ScanJobs` 201 with its `Location`
  rewritten, `NextDocument` 200 with the page, then 404 once the job has no more pages.
- **Fedora guest**, the same printer: ipp-usb publishes the scanner, which SANE lists both
  through sane-airscan and through HP's hpaio; KDE's Skanpage scans, every request under
  `/eSCL` (`ScannerCapabilities`, `ScannerStatus`, `ScanJobs`, `NextDocument`, `DELETE` of
  the job).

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
- Faxing (`/ipp/faxout`) is not relayed.
