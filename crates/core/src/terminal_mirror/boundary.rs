//! Frame complete PTY prefixes and find the end of an overlong control.
//! The emulators still interpret parameters and payloads.

use super::MAX_INCOMPLETE_BYTES;

#[derive(Clone, Copy, Default)]
pub(super) struct Boundary {
    mirror: Control,
    browser: Control,
    continuations: u8,
    c1_prefix: bool,
    /// Length of the incomplete UTF-8/control sequence, capped at the limit.
    pending_bytes: usize,
}

#[derive(Clone, Copy, Default)]
enum Control {
    #[default]
    Ground,
    Escape,
    Intermediate,
    Csi,
    Osc,
    Dcs,
    StringPayload,
}

impl Boundary {
    /// Return the last complete offset, the scanned length and whether an
    /// incomplete control reached the limit. Leave that last byte for discard
    /// so a new escape at the cutoff can still start the next control.
    pub(super) fn scan(&mut self, bytes: &[u8]) -> (usize, usize, bool) {
        let mut complete = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            let before = *self;
            self.observe(byte);
            if self.complete() {
                complete = index + 1;
            }
            if self.at_limit() {
                *self = before;
                return (complete, index, true);
            }
        }
        (complete, bytes.len(), false)
    }

    /// Consume the remainder of a control without storing its payload. A
    /// fresh ESC belongs to the next sequence, including the two-byte ST.
    pub(super) fn discard(&mut self, bytes: &[u8]) -> usize {
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == 0x1b {
                *self = Self::default();
                return index;
            }
            // A Unicode ST ends a control string. VTE also accepts the
            // single-byte ST within a DCS payload, outside UTF-8.
            let ends_string = byte == 0x9c
                && [self.mirror, self.browser].into_iter().any(|state| {
                    (self.c1_prefix && state.is_string())
                        || (self.continuations == 0 && matches!(state, Control::Dcs))
                });
            if ends_string {
                *self = Self::default();
                return index + 1;
            }
            self.observe(byte);
            if self.complete() {
                return index + 1;
            }
        }
        bytes.len()
    }

    fn observe(&mut self, byte: u8) {
        self.mirror.observe(byte);
        self.browser.observe(byte);
        // Xterm also interprets Unicode C1 controls. VTE interprets the
        // usual 7-bit ESC sequences instead; require both to be safe.
        if self.c1_prefix {
            self.browser.observe_c1(byte);
        }
        self.c1_prefix = byte == 0xc2;
        self.continuations = match byte {
            0x80..=0xbf => self.continuations.saturating_sub(1),
            0xc2..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf4 => 3,
            _ => 0,
        };
        if self.complete() {
            self.pending_bytes = 0;
        } else if !self.at_limit() {
            self.pending_bytes += 1;
        }
    }

    fn at_limit(&self) -> bool {
        self.pending_bytes == MAX_INCOMPLETE_BYTES
    }

    pub(super) fn complete(&self) -> bool {
        self.continuations == 0
            && matches!(self.mirror, Control::Ground)
            && matches!(self.browser, Control::Ground)
    }
}

impl Control {
    fn is_string(self) -> bool {
        matches!(self, Self::Osc | Self::Dcs | Self::StringPayload)
    }

    fn observe(&mut self, byte: u8) {
        *self = match (*self, byte) {
            (_, 0x18 | 0x1a) => Self::Ground, // CAN or SUB cancels a control.
            (_, 0x1b) => Self::Escape,
            (Self::Escape, b'[') => Self::Csi,
            (Self::Escape, b']') => Self::Osc,
            (Self::Escape, b'P') => Self::Dcs,
            (Self::Escape, b'X' | b'^' | b'_') => Self::StringPayload,
            (Self::Escape, 0x20..=0x2f) => Self::Intermediate,
            (Self::Escape | Self::Intermediate, 0x30..=0x7e)
            | (Self::Csi, 0x40..=0x7e)
            | (Self::Osc, 0x07) => Self::Ground,
            (state, _) => state,
        };
    }

    fn observe_c1(&mut self, byte: u8) {
        *self = match byte {
            0x9b => Self::Csi,
            0x9d => Self::Osc,
            0x90 => Self::Dcs,
            0x98 | 0x9e | 0x9f => Self::StringPayload,
            0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => Self::Ground,
            _ => *self,
        };
    }
}
