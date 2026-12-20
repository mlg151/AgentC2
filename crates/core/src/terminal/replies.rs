use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Mutex, TryLockError},
};

const REPLIES: &[(&[u8], &[u8])] = &[
    (b"\x1b[c", b"\x1b[?1;2c"),
    (b"\x1b[>c", b"\x1b[>0;276;0c"),
    (b"\x1b]10;?\x1b\\", b"\x1b]10;rgb:e3e3/f1f1/eeee\x1b\\"),
    (b"\x1b]11;?\x1b\\", b"\x1b]11;rgb:1010/1717/1919\x1b\\"),
    (b"\x1b]10;?\x07", b"\x1b]10;rgb:e3e3/f1f1/eeee\x1b\\"),
    (b"\x1b]11;?\x07", b"\x1b]11;rgb:1010/1717/1919\x1b\\"),
];

/// Answer tmux's device-attribute and default-color requests on the PTY that
/// emitted them. A renderer can parse a released client's output after a fit
/// has opened its replacement. Sending those late replies through the input
/// queue risks inserting terminal reports into the user's current command.
pub(super) struct ReplyReader<R, W> {
    reader: R,
    input: Arc<Mutex<W>>,
    pending: Vec<u8>,
    display: VecDeque<u8>,
    string: Option<StringControl>,
}

struct StringControl {
    osc: bool,
    escape: bool,
}

impl<R, W: Write> ReplyReader<R, W> {
    pub(super) fn new(reader: R, input: Arc<Mutex<W>>) -> Self {
        Self {
            reader,
            input,
            pending: Vec::new(),
            display: VecDeque::new(),
            string: None,
        }
    }

    fn filter(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.pending.extend_from_slice(chunk);
        let mut offset = 0;
        while let Some(&byte) = self.pending.get(offset) {
            if let Some(state) = &mut self.string {
                if matches!(byte, 0x18 | 0x1a)
                    || (state.osc && byte == 0x07)
                    || (state.escape && byte == b'\\')
                {
                    self.string = None;
                } else {
                    state.escape = byte == 0x1b;
                }
            } else if byte == 0x1b {
                let rest = &self.pending[offset..];
                if let Some((request, response)) = REPLIES
                    .iter()
                    .find(|(request, _)| rest.starts_with(request))
                {
                    match self.input.try_lock() {
                        Ok(mut input) => {
                            input.write_all(response)?;
                            input.flush()?;
                        }
                        // tmux accepts fallback features if a probe expires.
                        // Keep draining output during a blocked operator write.
                        Err(TryLockError::WouldBlock) => {}
                        Err(TryLockError::Poisoned(_)) => {
                            return Err(io::Error::other("Terminal input lock poisoned"));
                        }
                    }
                    offset += request.len();
                    continue;
                }
                if REPLIES.iter().any(|(request, _)| request.starts_with(rest)) {
                    break;
                }
                if let Some(&kind @ (b']' | b'P' | b'X' | b'^' | b'_')) = rest.get(1) {
                    self.string = Some(StringControl {
                        osc: kind == b']',
                        escape: false,
                    });
                }
            }
            self.display.push_back(byte);
            offset += 1;
        }
        self.pending.drain(..offset);
        Ok(())
    }
}

impl<R: Read, W: Write> Read for ReplyReader<R, W> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        while self.display.is_empty() {
            let mut chunk = [0; 4096];
            let count = self.reader.read(&mut chunk)?;
            if count == 0 {
                self.display.extend(self.pending.drain(..));
                break;
            }
            self.filter(&chunk[..count])?;
        }
        self.display.read(bytes)
    }
}
