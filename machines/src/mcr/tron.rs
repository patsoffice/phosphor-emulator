//! Tron (1982, Bally Midway) on the MCR II platform.
//!
//! The board is [`crate::mcr::mcr2`], unchanged: MAME puts Tron and Satan's Hollow
//! on the same `mcr_90010` machine config, the same `init_mcr_90010`, and the
//! same ROT90 orientation, and neither game installs a Super Sound I/O custom
//! input or output callback. So this file is the cartridge and nothing else:
//! ROMs, controls, and the option switches at B3.
//!
//! The one thing Tron needs that Satan's Hollow does not is a **spinner**. The
//! player aims with a dial and moves with an 8-way stick, and the dial is an
//! absolute byte the game reads on SSIO input port 1 rather than a switch, so
//! the game carries input state of its own: relative motion accumulates into a
//! counter that is driven onto the port once per frame.

use phosphor_core::core::input::{DrainPolicy, RelativeCounter};
use phosphor_core::core::machine::{
    ActionRole, AnalogAxisKind, DefaultBinding, DipApplyTiming, DipChoice, DipOption,
    DipSwitchBank, Direction, InputControl, InputEvent, InputId, InputKind, MouseControl,
};
use phosphor_macros::Saveable;

use crate::mcr::mcr2::{self, Mcr2Board};
use crate::mcr::mcr2_machine::{Mcr2, Mcr2Game, Mcr2Inputs};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};
use crate::set_bit_active_low;

// ---------------------------------------------------------------------------
// ROM definitions (from MAME mcr.cpp - tron parent set, the 8/9 revision)
// ---------------------------------------------------------------------------

/// Main program, on the Super CPU board (90010).
static TRON_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0xC000, // 48KB (6 x 8KB)
    entries: &[
        RomEntry {
            name: "scpu-pga_lctn-c2_tron_aug_9.c2",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0x0de0471a],
        },
        RomEntry {
            name: "scpu-pgb_lctn-c3_tron_aug_9.c3",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x8ddf8717],
        },
        RomEntry {
            name: "scpu-pgc_lctn-c4_tron_aug_9.c4",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x4241e3a0],
        },
        RomEntry {
            name: "scpu-pgd_lctn-c5_tron_aug_9.c5",
            size: 0x2000,
            offset: 0x6000,
            crc32: &[0x035d2fe7],
        },
        RomEntry {
            name: "scpu-pge_lctn-c6_tron_aug_9.c6",
            size: 0x2000,
            offset: 0x8000,
            crc32: &[0x24c185d8],
        },
        RomEntry {
            name: "scpu-pgf_lctn-c7_tron_aug_9.c7",
            size: 0x2000,
            offset: 0xA000,
            crc32: &[0x38c4bbaf],
        },
    ],
};

/// Sound program, on the Super Sound I/O board (90913). Same 16 KB window as
/// Satan's Hollow: 12 KB of ROM and 4 KB the board does not fill.
static TRON_SOUND_ROM: RomRegion = RomRegion {
    size: 0x4000,
    entries: &[
        RomEntry {
            name: "ssi-0a_lctn-a7_tron.a7",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0x765e6eba],
        },
        RomEntry {
            name: "ssi-0b_lctn-a8_tron.a8",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x1b90ccdd],
        },
        RomEntry {
            name: "ssi-0c_lctn-a9_tron.a9",
            size: 0x1000,
            offset: 0x2000,
            crc32: &[0x3a4bc629],
        },
    ],
};

/// Background (tile) graphics, on the Super CPU board (90010).
static TRON_BG_ROM: RomRegion = RomRegion {
    size: 0x4000, // 16KB (2 x 8KB)
    entries: &[
        RomEntry {
            name: "scpu-bgg_lctn-g3_tron.g3",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0x1a9ed2f5],
        },
        RomEntry {
            name: "scpu-bgh_lctn-g4_tron.g4",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x3220f974],
        },
    ],
};

/// Sprite graphics, on the MCR/II Video Gen board (91399).
static TRON_FG_ROM: RomRegion = RomRegion {
    size: 0x8000, // 32KB (4 x 8KB)
    entries: &[
        RomEntry {
            name: "vga_lctn-e1_tron.e1",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xbc036d1d],
        },
        RomEntry {
            name: "vgb_lctn-dc1_tron.dc1",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x58ee14d3],
        },
        RomEntry {
            name: "vgc_lctn-cb1_tron.cb1",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x3329f9d4],
        },
        RomEntry {
            name: "vgd_lctn-a1_tron.a1",
            size: 0x2000,
            offset: 0x6000,
            crc32: &[0x9743f873],
        },
    ],
};

// ---------------------------------------------------------------------------
// Input definitions
// ---------------------------------------------------------------------------
//
// Port assignments from MAME's INPUT_PORTS_START(tron). Everything digital is
// ACTIVE LOW; the spinner is an absolute byte.
//
//   IP0  bit 0 coin 1, 1 coin 2, 2 start 1, 3 start 2, 4 fire,
//        5 tilt, 6 service 1, 7 the service/self-test switch
//   IP1  the aiming spinner, 8 bits
//   IP2  bits 0-3 the 8-way stick (left, right, up, down)
//   IP3  the option switches at B3
//
// The cocktail duplicates (IP2 bits 4-7, IP3 bit 7, and the second spinner on
// IP4) are deliberately not wired: the cabinet DIP is modeled as a switch, but
// a second player's controls need a cocktail input model this machine does not
// have, and MAME marks the later Tron sets MACHINE_NO_COCKTAIL anyway.

const INPUT_COIN1: u8 = 0;
const INPUT_COIN2: u8 = 1;
const INPUT_START1: u8 = 2;
const INPUT_START2: u8 = 3;
const INPUT_FIRE: u8 = 4;
const INPUT_TILT: u8 = 5;
const INPUT_SERVICE: u8 = 6;
const INPUT_LEFT: u8 = 7;
const INPUT_RIGHT: u8 = 8;
const INPUT_UP: u8 = 9;
const INPUT_DOWN: u8 = 10;
// The aim dial. The analog id is deliberately distinct from the digital ones:
// there is a single InputId namespace. The two digital aim controls exist
// because the dial is not a direction a stick can hold, so a keyboard player
// needs something to turn it with.
const INPUT_AIM_LEFT: u8 = 11;
const INPUT_AIM_RIGHT: u8 = 12;
const INPUT_SPINNER: u8 = 13;

const TRON_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_COIN1 as u16),
        stable_name: "coin1",
        label: "Coin 1",
        kind: InputKind::Coin,
        player: None,
        default_bindings: crate::input_defaults::COIN,
    },
    InputControl {
        id: InputId(INPUT_COIN2 as u16),
        stable_name: "coin2",
        label: "Coin 2",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_START1 as u16),
        stable_name: "p1_start",
        label: "P1 Start",
        kind: InputKind::Start,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_START,
    },
    InputControl {
        id: InputId(INPUT_START2 as u16),
        stable_name: "p2_start",
        label: "P2 Start",
        kind: InputKind::Start,
        player: Some(2),
        default_bindings: crate::input_defaults::P2_START,
    },
    InputControl {
        id: InputId(INPUT_FIRE as u16),
        stable_name: "p1_fire",
        label: "P1 Fire",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(1),
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_TILT as u16),
        stable_name: "tilt",
        label: "Tilt",
        kind: InputKind::Button,
        player: None,
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_SERVICE as u16),
        stable_name: "service",
        label: "Service",
        kind: InputKind::Service,
        player: None,
        default_bindings: crate::input_defaults::SERVICE,
    },
    InputControl {
        id: InputId(INPUT_LEFT as u16),
        stable_name: "p1_left",
        label: "P1 Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT,
    },
    InputControl {
        id: InputId(INPUT_RIGHT as u16),
        stable_name: "p1_right",
        label: "P1 Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_UP as u16),
        stable_name: "p1_up",
        label: "P1 Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP,
    },
    InputControl {
        id: InputId(INPUT_DOWN as u16),
        stable_name: "p1_down",
        label: "P1 Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN,
    },
    InputControl {
        id: InputId(INPUT_AIM_LEFT as u16),
        stable_name: "p1_aim_left",
        label: "P1 Aim Left",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_LEFT,
    },
    InputControl {
        id: InputId(INPUT_AIM_RIGHT as u16),
        stable_name: "p1_aim_right",
        label: "P1 Aim Right",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_SPINNER as u16),
        stable_name: "p1_spinner",
        label: "P1 Aim Spinner",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(1),
        default_bindings: &[DefaultBinding::Mouse(MouseControl::AxisX)],
    },
];

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Tron's input state: the aiming dial's count.
///
/// IP1 carries the full 8-bit count, which the game differences frame to frame
/// to get the turn, so the counter is a true position over `0xFF` rather than
/// the signed nibble Tempest's POKEY presents.
///
/// `PORT_REVERSE` in MAME's table is why the counter is built inverted: the
/// cabinet reads the dial backwards.
#[derive(Saveable)]
pub struct TronInputs {
    spinner: RelativeCounter,
}

/// Held aim keys turn the dial 3 counts a frame, the same brisk-but-aimable
/// step Tempest uses.
///
/// `ClampCarry` rather than `ClampDrop`: the game differences the count, so a
/// large step does not alias into a stall or a reversal the way a signed 4-bit
/// read does, and keeping the remainder lets a fast flick coast the way a real
/// dial's momentum does. The step cap stays well inside the 127 at which a
/// one-frame delta would be ambiguous in an 8-bit count.
fn new_spinner() -> RelativeCounter {
    RelativeCounter::new(0xFF, 3, true, DrainPolicy::ClampCarry { max_step: 16 })
}

impl Default for TronInputs {
    fn default() -> Self {
        Self {
            spinner: new_spinner(),
        }
    }
}

impl Mcr2Inputs for TronInputs {
    fn handle_input(&mut self, board: &mut Mcr2Board, event: InputEvent) {
        match event {
            InputEvent::Button { id, pressed } => {
                // The dial's keys are not a port bit: they turn the counter.
                match id.0 as u8 {
                    INPUT_AIM_LEFT => {
                        self.spinner.set_held(false, pressed);
                        return;
                    }
                    INPUT_AIM_RIGHT => {
                        self.spinner.set_held(true, pressed);
                        return;
                    }
                    _ => {}
                }
                let (port, bit) = match id.0 as u8 {
                    INPUT_COIN1 => (0usize, 0u8),
                    INPUT_COIN2 => (0, 1),
                    INPUT_START1 => (0, 2),
                    INPUT_START2 => (0, 3),
                    INPUT_FIRE => (0, 4),
                    INPUT_TILT => (0, 5),
                    INPUT_SERVICE => (0, 6),
                    // IP2: the 8-way stick.
                    INPUT_LEFT => (2, 0),
                    INPUT_RIGHT => (2, 1),
                    INPUT_UP => (2, 2),
                    INPUT_DOWN => (2, 3),
                    _ => return,
                };
                let mut val = board.ssio.input_port(port);
                set_bit_active_low(&mut val, bit, pressed);
                board.ssio.set_input_port(port, val);
            }
            InputEvent::Relative { id, delta } if id.0 as u8 == INPUT_SPINNER => {
                self.spinner.add_delta(delta);
            }
            _ => {}
        }
    }

    fn begin_frame(&mut self, board: &mut Mcr2Board) {
        self.spinner.update();
        board.ssio.set_input_port(1, self.spinner.counter());
    }
}

// ---------------------------------------------------------------------------
// Option switches
// ---------------------------------------------------------------------------

/// IP3's power-on value: every switch of SW1 open, which is what MAME's
/// defaults read (2 coin meters, upright, continues allowed).
const TRON_IP3_POWER_ON: u8 = 0x00;

/// Tron's option switches: SW1, the DIP at B3 on the Sound I/O board, read
/// through the SSIO's IP3.
///
/// Only three of the eight bits do anything. The manual describes SW1 as a bank
/// of *ten* switches, of which 9 is unused and 10 is freeze video; where those
/// two are read is not established (MAME asks the same question in a comment),
/// and ten positions do not fit IP3's eight bits, so neither is modeled.
///
/// COINAGE IS NOT ON A SWITCH, the same as Satan's Hollow: it is set in the
/// self-test's machine setup and lives in NVRAM.
///
/// Bit 7 is the cocktail player's fire button rather than a switch, so it is
/// not offered as an option.
const TRON_DIP_BANKS: &[DipSwitchBank] = &[DipSwitchBank {
    name: "SW1 (B3)",
    options: &[
        DipOption {
            name: "Coin Meters",
            mask: 0x01,
            choices: &[
                DipChoice {
                    label: "2",
                    value: 0x00,
                },
                DipChoice {
                    label: "1",
                    value: 0x01,
                },
            ],
            apply: DipApplyTiming::Immediate,
            conditional: &[],
        },
        DipOption {
            name: "Cabinet",
            mask: 0x02,
            choices: &[
                DipChoice {
                    label: "Upright",
                    value: 0x00,
                },
                DipChoice {
                    label: "Cocktail",
                    value: 0x02,
                },
            ],
            apply: DipApplyTiming::Immediate,
            conditional: &[],
        },
        DipOption {
            name: "Allow Continue",
            mask: 0x04,
            choices: &[
                DipChoice {
                    label: "Yes",
                    value: 0x00,
                },
                DipChoice {
                    label: "No",
                    value: 0x04,
                },
            ],
            apply: DipApplyTiming::Immediate,
            conditional: &[],
        },
    ],
}];

// ---------------------------------------------------------------------------
// The game
// ---------------------------------------------------------------------------

/// Tron (1982, Bally Midway) on the MCR II platform.
pub struct Tron;

impl Mcr2Game for Tron {
    type Inputs = TronInputs;

    const MACHINE_ID: &'static str = "tron";
    const CONTROLS: &'static [InputControl] = TRON_CONTROLS;
    const DIP_BANKS: &'static [DipSwitchBank] = TRON_DIP_BANKS;
    const IP3_POWER_ON: u8 = TRON_IP3_POWER_ON;

    fn load_rom_set(board: &mut Mcr2Board, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let prog_data = TRON_PROGRAM_ROM.load(rom_set)?;
        board.map.load_region(mcr2::Region::Rom, &prog_data);

        let sound_data = TRON_SOUND_ROM.load(rom_set)?;
        board.ssio.load_rom(&sound_data);

        let bg_data = TRON_BG_ROM.load(rom_set)?;
        let fg_data = TRON_FG_ROM.load(rom_set)?;
        board.decode_gfx(&bg_data, &fg_data);

        Ok(())
    }
}

/// Tron, as the registry and the frontend see it.
pub type TronSystem = Mcr2<Tron>;

crate::impl_board_delegation!(TronSystem, board, mcr2::TIMING, overlay_stats, orientation);
crate::impl_map_debug_trace!(TronSystem, board.map);

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(TronSystem, "tron", &["tron"], TRON_CONTROLS);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::{InputConfigurable, MachineCore};

    fn press(sys: &mut TronSystem, id: u8, pressed: bool) {
        sys.handle_input(InputEvent::Button {
            id: InputId(id as u16),
            pressed,
        });
    }

    #[test]
    fn the_switch_inputs_are_active_low_on_the_ports_mame_names() {
        let mut sys = TronSystem::new();
        assert_eq!(sys.board.ssio.input_port(0), 0xFF);
        assert_eq!(sys.board.ssio.input_port(2), 0xFF);

        // IP0 bit 4 is fire, which is what separates Tron's IP0 from Satan's
        // Hollow's: there the player buttons are all on IP1.
        press(&mut sys, INPUT_FIRE, true);
        assert_eq!(sys.board.ssio.input_port(0), 0xEF);
        press(&mut sys, INPUT_FIRE, false);
        assert_eq!(sys.board.ssio.input_port(0), 0xFF);

        // The 8-way stick is IP2 bits 0-3, in the order left, right, up, down.
        for (id, expect) in [
            (INPUT_LEFT, 0xFEu8),
            (INPUT_RIGHT, 0xFD),
            (INPUT_UP, 0xFB),
            (INPUT_DOWN, 0xF7),
        ] {
            press(&mut sys, id, true);
            assert_eq!(sys.board.ssio.input_port(2), expect);
            press(&mut sys, id, false);
            assert_eq!(sys.board.ssio.input_port(2), 0xFF);
        }
    }

    #[test]
    fn the_aim_keys_turn_the_dial_rather_than_clearing_a_port_bit() {
        let mut sys = TronSystem::new();
        let ports_before: Vec<u8> = (0..4).map(|p| sys.board.ssio.input_port(p)).collect();

        press(&mut sys, INPUT_AIM_RIGHT, true);
        // The counter only moves when the frame drives it.
        sys.inputs.begin_frame(&mut sys.board);

        // IP1 carries the dial; no switch port may have moved.
        for p in [0usize, 2, 3] {
            assert_eq!(
                sys.board.ssio.input_port(p),
                ports_before[p],
                "aim key disturbed IP{p}"
            );
        }
        assert_ne!(
            sys.board.ssio.input_port(1),
            ports_before[1],
            "aim key did not turn the dial"
        );
    }

    #[test]
    fn the_dial_counts_the_two_directions_opposite_ways_and_wraps() {
        let mut sys = TronSystem::new();

        press(&mut sys, INPUT_AIM_RIGHT, true);
        sys.inputs.begin_frame(&mut sys.board);
        let right = sys.board.ssio.input_port(1);
        press(&mut sys, INPUT_AIM_RIGHT, false);

        press(&mut sys, INPUT_AIM_LEFT, true);
        sys.inputs.begin_frame(&mut sys.board);
        sys.inputs.begin_frame(&mut sys.board);
        let left = sys.board.ssio.input_port(1);
        press(&mut sys, INPUT_AIM_LEFT, false);

        // One frame of aim-right leaves the counter at -3, because the cabinet
        // reads the dial inverted; two frames of aim-left take it back up
        // through zero to +3. The counter is 8 bits and wraps rather than
        // saturating, which is the whole reason the game differences it.
        assert_eq!(right, 0u8.wrapping_sub(3));
        assert_eq!(left, 3);
        assert_eq!(left, right.wrapping_add(6));
    }

    #[test]
    fn a_mouse_flick_is_rate_limited_but_not_discarded() {
        let mut sys = TronSystem::new();
        sys.handle_input(InputEvent::Relative {
            id: InputId(INPUT_SPINNER as u16),
            delta: 40.0,
        });

        sys.inputs.begin_frame(&mut sys.board);
        let after_one = sys.board.ssio.input_port(1);
        // Clamped to the 16-count cap rather than jumping the whole 40.
        assert_eq!(after_one, 0u8.wrapping_sub(16));

        // The remainder carries, so the dial keeps coasting after the input
        // stopped: 40 total, not 16.
        sys.inputs.begin_frame(&mut sys.board);
        sys.inputs.begin_frame(&mut sys.board);
        assert_eq!(sys.board.ssio.input_port(1), 0u8.wrapping_sub(40));
    }

    #[test]
    fn a_reset_keeps_the_switch_positions() {
        let mut sys = TronSystem::new();
        sys.board.ssio.set_input_port(3, 0x05);
        sys.reset();
        assert_eq!(sys.board.ssio.input_port(3), 0x05);
    }

    #[test]
    fn the_rom_regions_are_the_sizes_the_board_expects() {
        assert_eq!(TRON_PROGRAM_ROM.size, 0xC000);
        assert_eq!(TRON_BG_ROM.size, 0x4000);
        assert_eq!(TRON_FG_ROM.size, 0x8000);
        // Each region's entries must tile it without overlap or a gap, except
        // the sound window, which the board deliberately leaves 4 KB short.
        for region in [&TRON_PROGRAM_ROM, &TRON_BG_ROM, &TRON_FG_ROM] {
            let mut next = 0usize;
            for entry in region.entries {
                assert_eq!(entry.offset, next, "{} is not contiguous", entry.name);
                next += entry.size;
            }
            assert_eq!(next, region.size);
        }
    }

    crate::dip_test_suite!(TronSystem, &[TRON_IP3_POWER_ON]);
}
