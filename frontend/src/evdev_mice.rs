//! Per-device mouse motion read straight from Linux evdev.
//!
//! Wayland gives a client one pointer per seat, and XWayland passes that on
//! as one X pointer device, so under either SDL backend every mouse on the
//! seat arrives under the same id and two mice cannot drive the two Marble
//! Madness trackballs separately. The kernel still sees each mouse as its own
//! `/dev/input/event*` node, so on a Wayland session this reads those nodes
//! directly and hands back motion tagged with a per-device slot, which the
//! emulator feeds through the same path as SDL mouse motion.
//!
//! It takes over from SDL only once two different mice have moved (see
//! [`EvdevMice::engaged`]); before that the shared pointer drives the game.
//!
//! Slots follow first-motion order, matching the SDL path: the first mouse to
//! move is slot 1, the next slot 2. A keyboard's mouse interface or an idle
//! mouse never moves, so it never takes a slot. A slot belongs to the device's
//! identity (name, physical path, serial), so a mouse unplugged and plugged
//! back in returns to its slot.
//!
//! Deltas are raw device counts, the same unaccelerated units SDL reports for
//! relative motion on Wayland by default, so a trackball moves at the speed it
//! did through SDL.
//!
//! Reading these nodes needs read access to them, which on most distributions
//! means membership of the `input` group. Without it nothing opens, the module
//! stays inactive, and the merged SDL pointer drives the trackballs as before.

// Elsewhere only the inert stub builds, leaving the decoding helpers unused
// outside their tests.
#![cfg_attr(
    not(all(target_os = "linux", target_pointer_width = "64")),
    allow(dead_code)
)]

/// A device's capability bitmaps from sysfs, as the words the kernel prints
/// (most significant word first).
#[derive(Default)]
struct Capabilities {
    ev: Vec<u64>,
    rel: Vec<u64>,
    key: Vec<u64>,
}

const EV_SYN: u16 = 0x00;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const BTN_LEFT: u16 = 0x110;

/// Parse a sysfs capability bitmap such as `"70000 0 0 0 0"`: hex words
/// separated by spaces, most significant first. Each word is an `unsigned
/// long`; on the 64-bit targets this module builds for, that is 64 bits.
fn parse_bitmap(text: &str) -> Vec<u64> {
    text.split_whitespace()
        .filter_map(|word| u64::from_str_radix(word, 16).ok())
        .collect()
}

/// Whether bit `n` is set in a bitmap from [`parse_bitmap`].
fn has_bit(words: &[u64], n: u16) -> bool {
    let n = usize::from(n);
    let (word, bit) = (n / 64, n % 64);
    words.len() > word && words[words.len() - 1 - word] & (1 << bit) != 0
}

/// Whether a device is a relative pointer with a primary button: a mouse or
/// trackball. Touchpads report absolute positions and are left to SDL.
fn is_relative_mouse(caps: &Capabilities) -> bool {
    has_bit(&caps.ev, EV_REL)
        && has_bit(&caps.rel, REL_X)
        && has_bit(&caps.rel, REL_Y)
        && has_bit(&caps.key, BTN_LEFT)
}

/// Turns one device's event stream into per-report motion.
///
/// The kernel groups the axes of one movement into a report closed by
/// `SYN_REPORT`. On `SYN_DROPPED` its buffer overflowed and the events up to
/// the next report are partial, so they are thrown away rather than applied.
#[derive(Default)]
struct Decoder {
    dx: i32,
    dy: i32,
    dropping: bool,
}

impl Decoder {
    /// Feed one event; returns the report's motion when a report closes with
    /// any movement in it.
    fn feed(&mut self, kind: u16, code: u16, value: i32) -> Option<(i32, i32)> {
        match (kind, code) {
            (EV_REL, REL_X) if !self.dropping => self.dx += value,
            (EV_REL, REL_Y) if !self.dropping => self.dy += value,
            (EV_SYN, SYN_DROPPED) => {
                self.dropping = true;
                (self.dx, self.dy) = (0, 0);
            }
            (EV_SYN, SYN_REPORT) => {
                let was_dropping = std::mem::take(&mut self.dropping);
                let motion = (std::mem::take(&mut self.dx), std::mem::take(&mut self.dy));
                if !was_dropping && motion != (0, 0) {
                    return Some(motion);
                }
            }
            _ => {}
        }
        None
    }
}

/// First-motion slot assignment keyed by device identity.
#[derive(Default)]
struct Slots {
    seen: Vec<String>,
}

impl Slots {
    /// The slot for `identity`, claiming the next one on first motion.
    fn slot_for(&mut self, identity: &str) -> Option<u8> {
        let pos = match self.seen.iter().position(|id| id == identity) {
            Some(pos) => pos,
            None => {
                self.seen.push(identity.to_string());
                log::debug!(
                    "evdev mouse {identity:?} assigned to slot {}",
                    self.seen.len()
                );
                self.seen.len() - 1
            }
        };
        u8::try_from(pos + 1).ok()
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{Capabilities, Decoder, Slots, is_relative_mouse, parse_bitmap};

    /// How often to look for mice plugged in after startup.
    const RESCAN_EVERY: Duration = Duration::from_secs(2);

    /// One `struct input_event`: a timestamp, then type, code and value.
    const EVENT_SIZE: usize = std::mem::size_of::<libc::input_event>();

    struct Device {
        path: PathBuf,
        identity: String,
        file: File,
        decoder: Decoder,
    }

    /// The readable relative mice on this machine, polled once per frame.
    pub struct EvdevMice {
        devices: Vec<Device>,
        slots: Slots,
        last_scan: Instant,
        reported_denied: bool,
    }

    impl EvdevMice {
        pub fn open() -> Self {
            let mut mice = EvdevMice {
                devices: Vec::new(),
                slots: Slots::default(),
                last_scan: Instant::now(),
                reported_denied: false,
            };
            mice.scan();
            mice
        }

        /// Whether per-device routing should take over from SDL: two
        /// different readable mice have moved. Counting readable nodes is not
        /// enough, because they are not all mice a player uses: a Steam
        /// Controller's mouse interfaces are readable through Steam's udev
        /// rules while the real mice beside them are not, and taking over then
        /// would leave the trackball reading devices that never move. Until a
        /// second mouse moves, the SDL pointer (which also covers a touchpad,
        /// left out here) drives the game exactly as before.
        pub fn engaged(&self) -> bool {
            self.slots.seen.len() >= 2
        }

        /// Motion since the last call, as (slot, dx, dy) in report order.
        pub fn poll(&mut self) -> Vec<(u8, f32, f32)> {
            let mut motion = Vec::new();
            self.read_all(|slots, device, dx, dy| {
                if let Some(slot) = slots.slot_for(&device.identity) {
                    motion.push((slot, dx as f32, dy as f32));
                }
            });
            motion
        }

        /// Read and throw away pending motion: the window is not taking mouse
        /// input, and motion it did not see must not land when it starts to.
        pub fn discard(&mut self) {
            self.read_all(|_, _, _, _| {});
        }

        fn read_all(&mut self, mut deliver: impl FnMut(&mut Slots, &Device, i32, i32)) {
            if self.last_scan.elapsed() >= RESCAN_EVERY {
                self.scan();
            }
            let mut buf = [0u8; EVENT_SIZE * 64];
            let slots = &mut self.slots;
            self.devices.retain_mut(|device| {
                loop {
                    match device.file.read(&mut buf) {
                        Ok(0) => return true,
                        Ok(n) => {
                            for event in buf[..n].as_chunks::<EVENT_SIZE>().0 {
                                // The timestamp leads; type, code and value
                                // are the last 8 bytes on every layout.
                                let tail = &event[EVENT_SIZE - 8..];
                                let kind = u16::from_ne_bytes([tail[0], tail[1]]);
                                let code = u16::from_ne_bytes([tail[2], tail[3]]);
                                let value =
                                    i32::from_ne_bytes([tail[4], tail[5], tail[6], tail[7]]);
                                if let Some((dx, dy)) = device.decoder.feed(kind, code, value) {
                                    deliver(slots, device, dx, dy);
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => {
                            log::debug!("evdev mouse {:?} gone: {e}", device.path);
                            return false;
                        }
                    }
                }
            });
        }

        /// Open every relative mouse in `/dev/input` that is not open yet.
        fn scan(&mut self) {
            self.last_scan = Instant::now();
            let Ok(entries) = std::fs::read_dir("/dev/input") else {
                return;
            };
            let mut denied = 0;
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(node) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !node.starts_with("event") || self.devices.iter().any(|d| d.path == path) {
                    continue;
                }
                let sys = Path::new("/sys/class/input").join(node).join("device");
                if !is_relative_mouse(&capabilities(&sys)) {
                    continue;
                }
                match OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&path)
                {
                    Ok(file) => {
                        let identity = identity(&sys);
                        log::debug!("evdev mouse {identity:?} opened at {path:?}");
                        self.devices.push(Device {
                            path,
                            identity,
                            file,
                            decoder: Decoder::default(),
                        });
                    }
                    Err(e) if e.kind() == ErrorKind::PermissionDenied => denied += 1,
                    Err(e) => log::debug!("evdev mouse {path:?} would not open: {e}"),
                }
            }
            if denied > 0 && !self.reported_denied {
                self.reported_denied = true;
                log::debug!(
                    "{denied} evdev mice not readable (join the input group for \
                     per-mouse trackballs on Wayland); using the shared pointer"
                );
            }
        }
    }

    fn capabilities(sys: &Path) -> Capabilities {
        let read = |name: &str| {
            std::fs::read_to_string(sys.join("capabilities").join(name))
                .map(|text| parse_bitmap(&text))
                .unwrap_or_default()
        };
        Capabilities {
            ev: read("ev"),
            rel: read("rel"),
            key: read("key"),
        }
    }

    /// Name, physical path and serial: two mice of the same model on
    /// different ports differ in the physical path.
    fn identity(sys: &Path) -> String {
        let read = |name: &str| {
            std::fs::read_to_string(sys.join(name))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        format!("{} ({}{})", read("name"), read("phys"), read("uniq"))
    }
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
mod imp {
    /// No evdev here: never active, so SDL's pointer drives the trackballs.
    pub struct EvdevMice;

    impl EvdevMice {
        pub fn open() -> Self {
            EvdevMice
        }
        pub fn engaged(&self) -> bool {
            false
        }
        pub fn poll(&mut self) -> Vec<(u8, f32, f32)> {
            Vec::new()
        }
        pub fn discard(&mut self) {}
    }
}

pub use imp::EvdevMice;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmaps_read_most_significant_word_first() {
        // A mouse's key bitmap: BTN_LEFT (0x110) sits in the fifth word from
        // the right, bit 16 of it.
        let key = parse_bitmap("1f0000 0 0 0 0\n");
        assert!(has_bit(&key, BTN_LEFT));
        assert!(!has_bit(&key, 0x100));
        assert!(!has_bit(&key, 0x1000), "past the end is unset");
        let rel = parse_bitmap("1943");
        assert!(has_bit(&rel, REL_X) && has_bit(&rel, REL_Y));
    }

    #[test]
    fn only_relative_pointers_with_a_button_count_as_mice() {
        let mouse = Capabilities {
            ev: parse_bitmap("17"),
            rel: parse_bitmap("1943"),
            key: parse_bitmap("1f0000 0 0 0 0"),
        };
        assert!(is_relative_mouse(&mouse));
        // A touchpad: absolute axes, no REL_X/REL_Y.
        let touchpad = Capabilities {
            ev: parse_bitmap("b"),
            rel: parse_bitmap("0"),
            key: parse_bitmap("e520 10000 0 0 0 0"),
        };
        assert!(!is_relative_mouse(&touchpad));
        // A scroll-only device: relative wheel, no pointer axes.
        let wheel = Capabilities {
            ev: parse_bitmap("7"),
            rel: parse_bitmap("100"),
            key: parse_bitmap("1f0000 0 0 0 0"),
        };
        assert!(!is_relative_mouse(&wheel));
    }

    #[test]
    fn a_report_delivers_its_summed_motion_once() {
        let mut d = Decoder::default();
        assert_eq!(d.feed(EV_REL, REL_X, 3), None);
        assert_eq!(d.feed(EV_REL, REL_Y, -2), None);
        assert_eq!(d.feed(EV_REL, REL_X, 1), None);
        assert_eq!(d.feed(EV_SYN, SYN_REPORT, 0), Some((4, -2)));
        // A report with no motion (a button press) delivers nothing.
        assert_eq!(d.feed(EV_SYN, SYN_REPORT, 0), None);
    }

    #[test]
    fn dropped_events_discard_the_partial_report() {
        let mut d = Decoder::default();
        d.feed(EV_REL, REL_X, 5);
        d.feed(EV_SYN, SYN_DROPPED, 0);
        d.feed(EV_REL, REL_X, 7);
        assert_eq!(d.feed(EV_SYN, SYN_REPORT, 0), None);
        // The next report is whole again.
        d.feed(EV_REL, REL_Y, 2);
        assert_eq!(d.feed(EV_SYN, SYN_REPORT, 0), Some((0, 2)));
    }

    #[test]
    fn slots_follow_first_motion_and_survive_a_replug() {
        let mut slots = Slots::default();
        assert_eq!(slots.slot_for("mouse b"), Some(1));
        assert_eq!(slots.slot_for("mouse a"), Some(2));
        assert_eq!(slots.slot_for("mouse b"), Some(1));
    }
}
