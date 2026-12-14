// SPDX-License-Identifier: MPL-2.0

//! Messages over a data channel that may not fit in one: those larger than [`MAX_CHUNK`] go in
//! fragments. The printer and IPP messages have a fragment variant for this.

use prost::Message;

use crate::v1::{
    IppFragment, IppMessage, PrinterFragment, PrinterMessage, ipp_message, printer_message,
};
use crate::{MAX_CHUNK, MAX_IPP_MESSAGE};

/// A message type with a fragment variant.
pub trait Fragmented: Message + Default + Sized {
    /// The largest message put back together.
    const MAX: usize;
    fn fragment(part: Vec<u8>, last: bool) -> Self;
    /// The fragment this message is, if it is one: `(part, last)`.
    fn into_fragment(self) -> Result<(Vec<u8>, bool), Self>;
}

impl Fragmented for PrinterMessage {
    /// Capabilities and a ticket of 4 MiB each, with room to spare.
    const MAX: usize = 9 * 1024 * 1024;

    fn fragment(part: Vec<u8>, last: bool) -> Self {
        Self {
            message: Some(printer_message::Message::Fragment(PrinterFragment {
                part,
                last,
            })),
        }
    }

    fn into_fragment(self) -> Result<(Vec<u8>, bool), Self> {
        match self.message {
            Some(printer_message::Message::Fragment(f)) => Ok((f.part, f.last)),
            message => Err(Self { message }),
        }
    }
}

impl Fragmented for IppMessage {
    /// A printer's attributes, with room to spare.
    const MAX: usize = MAX_IPP_MESSAGE;

    fn fragment(part: Vec<u8>, last: bool) -> Self {
        Self {
            message: Some(ipp_message::Message::Fragment(IppFragment { part, last })),
        }
    }

    fn into_fragment(self) -> Result<(Vec<u8>, bool), Self> {
        match self.message {
            Some(ipp_message::Message::Fragment(f)) => Ok((f.part, f.last)),
            message => Err(Self { message }),
        }
    }
}

/// The data channel messages that carry `message`: itself when it fits, otherwise its encoded
/// bytes in fragments, to send one after the other with nothing in between.
pub fn encode<M: Fragmented>(message: &M) -> Vec<Vec<u8>> {
    let bytes = message.encode_to_vec();
    if bytes.len() <= MAX_CHUNK {
        return vec![bytes];
    }
    let count = bytes.len().div_ceil(MAX_CHUNK);
    bytes
        .chunks(MAX_CHUNK)
        .enumerate()
        .map(|(i, part)| M::fragment(part.to_vec(), i + 1 == count).encode_to_vec())
        .collect()
}

/// Why a data channel message does not make a message.
#[derive(Debug)]
pub enum ReassembleError {
    Decode(prost::DecodeError),
    /// The fragments add up to more than any message should.
    TooLarge,
}

impl std::fmt::Display for ReassembleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decode(e) => write!(f, "undecodable message: {e}"),
            Self::TooLarge => f.write_str("message too large"),
        }
    }
}

impl std::error::Error for ReassembleError {}

impl From<prost::DecodeError> for ReassembleError {
    fn from(e: prost::DecodeError) -> Self {
        Self::Decode(e)
    }
}

/// Puts fragmented messages back together.
pub struct Reassembler<M> {
    pending: Vec<u8>,
    _message: std::marker::PhantomData<M>,
}

impl<M> Default for Reassembler<M> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            _message: std::marker::PhantomData,
        }
    }
}

impl<M: Fragmented> Reassembler<M> {
    /// A data channel message: the message it completes, if any. A whole message ends the
    /// fragments before it, if any: their message was not sent whole (fragments go with nothing
    /// in between, see [`encode`]).
    pub fn push(&mut self, bytes: &[u8]) -> Result<Option<M>, ReassembleError> {
        let (part, last) = match M::decode(bytes)?.into_fragment() {
            Ok(fragment) => fragment,
            Err(message) => {
                self.pending.clear();
                return Ok(Some(message));
            }
        };
        self.pending.extend_from_slice(&part);
        if self.pending.len() > M::MAX {
            self.pending.clear();
            return Err(ReassembleError::TooLarge);
        }
        if !last {
            return Ok(None);
        }
        let whole = std::mem::take(&mut self.pending);
        Ok(Some(M::decode(whole.as_slice())?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{PrinterJobAck, PrinterJobData};

    fn job_data(size: usize) -> PrinterMessage {
        PrinterMessage {
            message: Some(printer_message::Message::JobData(PrinterJobData {
                job_id: 2,
                data: vec![0x5A; size],
            })),
        }
    }

    #[test]
    fn small_messages_go_whole() {
        let message = PrinterMessage {
            message: Some(printer_message::Message::JobAck(PrinterJobAck {
                job_id: 1,
                bytes: 5,
            })),
        };
        let parts = encode(&message);
        assert_eq!(parts.len(), 1);
        assert_eq!(
            Reassembler::<PrinterMessage>::default()
                .push(&parts[0])
                .unwrap(),
            Some(message)
        );
    }

    #[test]
    fn large_messages_go_in_fragments() {
        let message = job_data(1024 * 1024);
        let parts = encode(&message);
        assert!(parts.len() > 16);
        assert!(parts.iter().all(|p| p.len() <= MAX_CHUNK + 16));
        let mut reassembler = Reassembler::<PrinterMessage>::default();
        let (last, first) = parts.split_last().unwrap();
        for part in first {
            assert_eq!(reassembler.push(part).unwrap(), None);
        }
        assert_eq!(reassembler.push(last).unwrap(), Some(message));
    }

    #[test]
    fn one_fragment_per_chunk() {
        let message = job_data(256 * 1024);
        let parts = encode(&message);
        assert_eq!(parts.len(), 5);
        let mut reassembler = Reassembler::<PrinterMessage>::default();
        let (last, first) = parts.split_last().unwrap();
        for part in first {
            assert_eq!(reassembler.push(part).unwrap(), None);
        }
        assert_eq!(reassembler.push(last).unwrap(), Some(message));
    }

    /// Fragments cut short by a whole message are dropped: the next message is whole.
    #[test]
    fn a_whole_message_drops_the_fragments_before_it() {
        let parts = encode(&job_data(256 * 1024));
        let small = job_data(16);
        let mut reassembler = Reassembler::<PrinterMessage>::default();
        assert_eq!(reassembler.push(&parts[0]).unwrap(), None);
        assert_eq!(
            reassembler.push(&small.encode_to_vec()).unwrap(),
            Some(small)
        );
        let message = job_data(256 * 1024);
        let mut got = None;
        for part in encode(&message) {
            got = reassembler.push(&part).unwrap();
        }
        assert_eq!(got, Some(message));
    }

    #[test]
    fn ipp_responses_go_in_fragments() {
        let message = IppMessage {
            message: Some(ipp_message::Message::Response(crate::v1::IppResponse {
                exchange: 7,
                http_status: 200,
                body: vec![0x47; 200 * 1024],
                error: String::new(),
                content_type: String::new(),
            })),
        };
        let parts = encode(&message);
        assert_eq!(parts.len(), 4);
        let mut reassembler = Reassembler::<IppMessage>::default();
        let (last, first) = parts.split_last().unwrap();
        for part in first {
            assert_eq!(reassembler.push(part).unwrap(), None);
        }
        assert_eq!(reassembler.push(last).unwrap(), Some(message));
    }
}
