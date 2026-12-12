//! Module: hex_toolkit.wayland.wire
//! Purpose: Bound native Wayland socket frames and transfer owned shared-memory descriptors.
//! Created: 2026-12-10
//! Architecture: The client owns its Unix stream and object namespace. The existing isolated
//! Linux sendmsg boundary sends borrowed FDs once; no libwayland or foreign protocol code runs.
use std::{
    collections::VecDeque,
    io::{self, Write},
    os::{
        fd::{BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};
pub(super) const WORD: usize = 4;
const HEADER: usize = 8;
const MAX_PACKET: usize = 65532;
const MAX_PENDING: usize = 1024 * 1024;
const READ_SLICE: Duration = Duration::from_millis(2);
pub(super) fn bad(s: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s.to_string())
}
pub(super) fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|n| n.to_ne_bytes()).collect()
}
pub(super) fn string(s: &str) -> io::Result<Vec<u8>> {
    if s.len() > 4096 || s.contains('\0') {
        return Err(bad("Invalid Wayland string"));
    }
    let mut b = words(&[(s.len() + 1) as u32]);
    b.extend(s.as_bytes());
    b.push(0);
    b.resize(b.len().next_multiple_of(WORD), 0);
    Ok(b)
}
pub(super) struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }
    pub fn word(&mut self) -> io::Result<u32> {
        let b = self
            .bytes
            .get(self.at..self.at + WORD)
            .ok_or_else(|| bad("Short Wayland word"))?;
        self.at += WORD;
        Ok(u32::from_ne_bytes(b.try_into().map_err(bad)?))
    }
    pub fn text(&mut self) -> io::Result<String> {
        let n = self.word()? as usize;
        if n == 0 || n > 4097 {
            return Err(bad("Invalid Wayland string length"));
        }
        let b = self
            .bytes
            .get(self.at..self.at + n)
            .ok_or_else(|| bad("Short Wayland string"))?;
        if b[n - 1] != 0 || b[..n - 1].contains(&0) {
            return Err(bad("Invalid Wayland string termination"));
        }
        self.at = self
            .at
            .checked_add(n.next_multiple_of(WORD))
            .ok_or_else(|| bad("String overflow"))?;
        Ok(std::str::from_utf8(&b[..n - 1]).map_err(bad)?.into())
    }
    pub fn nullable_text(&mut self) -> io::Result<Option<String>> {
        let before = self.at;
        let n = self.word()?;
        if n == 0 {
            return Ok(None);
        }
        self.at = before;
        self.text().map(Some)
    }
    pub fn array(&mut self) -> io::Result<Vec<u8>> {
        let n = self.word()? as usize;
        if n > 65536 {
            return Err(bad("Wayland array budget exceeded"));
        }
        let value = self
            .bytes
            .get(self.at..self.at + n)
            .ok_or_else(|| bad("Short Wayland array"))?
            .to_vec();
        self.at += n.next_multiple_of(WORD);
        Ok(value)
    }
    pub fn end(&self) -> io::Result<()> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(bad("Unexpected Wayland event payload"))
        }
    }
}
pub(super) struct Wire {
    stream: UnixStream,
    pending: Vec<u8>,
    pub deadline: Duration,
    descriptors: VecDeque<OwnedFd>,
}
impl Wire {
    pub fn new(stream: UnixStream, deadline: Duration) -> io::Result<Self> {
        if deadline.is_zero() || deadline > Duration::from_secs(10) {
            return Err(bad("Invalid Wayland I/O deadline"));
        }
        stream.set_read_timeout(Some(READ_SLICE))?;
        stream.set_write_timeout(Some(deadline))?;
        Ok(Self {
            stream,
            pending: vec![],
            descriptors: VecDeque::new(),
            deadline,
        })
    }
    pub fn send(
        &mut self,
        id: u32,
        opcode: u16,
        body: &[u8],
        fd: Option<BorrowedFd<'_>>,
    ) -> io::Result<()> {
        let size = HEADER + body.len();
        if size > MAX_PACKET || size % WORD != 0 {
            return Err(bad("Wayland request exceeds framing bounds"));
        }
        let mut bytes = words(&[id, ((size as u32) << 16) | u32::from(opcode)]);
        bytes.extend(body);
        let prefix = if let Some(fd) = fd {
            crate::x11::linux_uapi::send_fd(&self.stream, &bytes, fd)?
        } else {
            0
        };
        if fd.is_some() && prefix == 0 {
            return Err(bad("Wayland FD transfer made no progress"));
        }
        self.stream.write_all(&bytes[prefix..])
    }
    pub fn receive(&mut self) -> io::Result<Option<(u32, u16, Vec<u8>)>> {
        if let Some(frame) = self.extract()? {
            return Ok(Some(frame));
        }
        let mut bytes = [0u8; 8192];
        match crate::x11::linux_uapi::receive_fds(&self.stream, &mut bytes) {
            Ok((0, _)) => return Err(bad("Wayland compositor disconnected")),
            Ok((n, descriptors)) => {
                if self.descriptors.len() + descriptors.len() > 64 {
                    return Err(bad("Wayland pending descriptor budget exceeded"));
                }
                self.descriptors.extend(descriptors);
                if self.pending.len() + n > MAX_PENDING {
                    return Err(bad("Wayland pending input budget exceeded"));
                }
                self.pending.extend(&bytes[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        self.extract()
    }
    pub fn take_fd(&mut self) -> io::Result<OwnedFd> {
        self.descriptors
            .pop_front()
            .ok_or_else(|| bad("Wayland event has no transferred descriptor"))
    }
    fn extract(&mut self) -> io::Result<Option<(u32, u16, Vec<u8>)>> {
        if self.pending.len() < HEADER {
            return Ok(None);
        }
        let mut c = Cursor::new(&self.pending[..HEADER]);
        let id = c.word()?;
        let header = c.word()?;
        let n = (header >> 16) as usize;
        if n < HEADER || n > MAX_PACKET || n % WORD != 0 {
            return Err(bad("Malformed Wayland frame size"));
        }
        if self.pending.len() < n {
            return Ok(None);
        }
        let b = self.pending[HEADER..n].to_vec();
        self.pending.drain(..n);
        Ok(Some((id, header as u16, b)))
    }
    pub fn until(&self) -> Instant {
        Instant::now() + self.deadline
    }
}
