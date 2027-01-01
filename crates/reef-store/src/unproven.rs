//! How far a connection is read before it shows a live token (ADR 0129
//! decision 13). A stream costs the server far more memory than the bytes that
//! open it, so both are counted: its first [`REQUESTS`] `HEADERS` frames and
//! [`BYTES`] bytes are read, and nothing after until one of those requests is
//! judged live. What is left unread waits, so that a client which sends a
//! burst as it connects loses none of it; where none is judged live within a
//! second the connection is closed, as what it goes on to send fills the
//! kernel's buffers instead.
//!
//! HTTP/2 lets a server lower its stream limit in a `SETTINGS` frame, but
//! neither `tonic` nor `hyper` changes one connection's after its start, so
//! the bound is on what is read.

/// The requests read of it. Each may be holding a header list of the 16 KiB
/// `hyper` allows, decoded from a few bytes, so what a connection costs grows
/// with this.
pub(crate) const REQUESTS: usize = 8;
/// The bytes read of it: room for the preface and a header block of that size,
/// twice over.
pub(crate) const BYTES: usize = 32 * 1024;

/// What a client sends before its first frame.
const PREFACE: usize = 24;
/// The bytes of a frame before its payload.
const FRAME: usize = 9;
const HEADERS: u8 = 1;

/// What is left to read of one connection, by where its frames end.
pub(crate) struct Share {
    bytes: usize,
    requests: usize,
    /// Of the frame being read, the header so far.
    header: [u8; FRAME],
    have: usize,
    /// What is left of the preface, or of a frame's payload.
    rest: usize,
}

impl Default for Share {
    fn default() -> Self {
        Self {
            bytes: BYTES,
            requests: 0,
            header: [0; FRAME],
            have: 0,
            rest: PREFACE,
        }
    }
}

impl Share {
    /// The most to read next, which ends no further than the frame header or
    /// the payload it is in; 0 once no more is to be read.
    pub(crate) fn room(&self) -> usize {
        if self.requests > REQUESTS {
            return 0;
        }
        let part = if self.rest > 0 {
            self.rest
        } else {
            FRAME - self.have
        };
        part.min(self.bytes)
    }

    /// Counts `read`, which is no longer than [`Self::room`] answered.
    pub(crate) fn count(&mut self, read: &[u8]) {
        self.bytes -= read.len();
        if self.rest > 0 {
            self.rest -= read.len();
            return;
        }
        self.header[self.have..self.have + read.len()].copy_from_slice(read);
        self.have += read.len();
        if self.have == FRAME {
            let [a, b, c, kind, ..] = self.header;
            self.rest = u32::from_be_bytes([0, a, b, c]) as usize;
            self.have = 0;
            // The payload of the one past the last is never read, so the
            // server does not open its stream.
            self.requests += usize::from(kind == HEADERS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: u8, length: usize) -> Vec<u8> {
        let mut frame = u32::try_from(length).unwrap().to_be_bytes()[1..].to_vec();
        frame.extend([kind, 0, 0, 0, 0, 1]);
        frame.resize(FRAME + length, 0);
        frame
    }

    /// How much of `sent` is read, at most `most` at once.
    fn read(sent: &[u8], most: usize) -> usize {
        let mut share = Share::default();
        let mut at = 0;
        while at < sent.len() {
            let next = share.room().min(most).min(sent.len() - at);
            if next == 0 {
                break;
            }
            share.count(&sent[at..at + next]);
            at += next;
        }
        at
    }

    #[test]
    fn requests_are_counted_however_the_bytes_arrive() {
        let mut sent = vec![0; PREFACE];
        // Settings, which are no request.
        sent.extend(frame(4, 0));
        for _ in 0..REQUESTS {
            sent.extend(frame(HEADERS, 3));
            sent.extend(frame(0, 5));
        }
        let all = sent.len();
        sent.extend(frame(HEADERS, 3));

        for most in [1, 7, 9, 4096] {
            // All but the last one's payload.
            assert_eq!(read(&sent, most), all + FRAME, "{most} at once");
        }
    }

    #[test]
    fn no_more_than_its_bytes_are_read() {
        let mut sent = vec![0; PREFACE];
        sent.extend(frame(0, BYTES));
        assert_eq!(read(&sent, 4096), BYTES);
    }
}
