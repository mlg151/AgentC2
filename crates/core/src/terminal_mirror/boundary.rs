//! A fence for redraw admission, not a terminal parser. It never executes or
//! rewrites input: only the emulators interpret parameters and payloads.

#[derive(Default)]
pub(super) struct Boundary {
    mirror: Control,
    browser: Control,
    continuations: u8,
    c1_prefix: bool,
    /// Length of the current incomplete UTF-8/control sequence. This is
    /// metadata only; the parser remains responsible for executing bytes.
    pub(super) pending_bytes: usize,
}

#[derive(Clone, Copy, Default)]
enum Control {
    #[default]
    Ground,
    Escape,
    Intermediate,
    Csi,
    Osc,
    StringPayload,
}

impl Boundary {
    pub(super) fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let was_complete = self.complete();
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
            } else if was_complete {
                self.pending_bytes = 1;
            } else {
                self.pending_bytes = self.pending_bytes.saturating_add(1);
            }
        }
    }

    pub(super) fn complete(&self) -> bool {
        self.continuations == 0
            && matches!(self.mirror, Control::Ground)
            && matches!(self.browser, Control::Ground)
    }
}

impl Control {
    fn observe(&mut self, byte: u8) {
        *self = match (*self, byte) {
            (_, 0x18 | 0x1a) => Self::Ground, // CAN or SUB cancels a control.
            (_, 0x1b) => Self::Escape,
            (Self::Escape, b'[') => Self::Csi,
            (Self::Escape, b']') => Self::Osc,
            (Self::Escape, b'P' | b'X' | b'^' | b'_') => Self::StringPayload,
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
            0x90 | 0x98 | 0x9e | 0x9f => Self::StringPayload,
            0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => Self::Ground,
            _ => *self,
        };
    }
}
