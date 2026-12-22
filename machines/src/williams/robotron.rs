use phosphor_core::core::machine::{Direction, InputControl, InputEvent, InputId, InputKind};
use phosphor_macros::Saveable;

use crate::rom_loader::{RomEntry, RomRegion};
use crate::set_bit_active_high;
use crate::williams::board::{self, WilliamsBoard};
use crate::williams::machine::{Williams, WilliamsGame, WilliamsInputs};

// Re-export decoder PROM under the game-specific name.
pub use crate::williams::board::WILLIAMS_DECODER_PROM as ROBOTRON_DECODER_PROM;

// ---------------------------------------------------------------------------
// Robotron ROM definitions (from MAME williams.cpp)
//
// Two main label variants: Blue (parent "robotron"), Yellow/Orange ("robotronyo").
// Each CRC32 slice lists accepted values across variants.
// The `name` field uses the MAME parent set filename as a fallback.
// ---------------------------------------------------------------------------

/// Banked program ROMs: 36KB at 0x0000-0x8FFF, nine 4KB chips.
/// These overlap video RAM and require ROM banking (register 0xC900).
pub static ROBOTRON_BANKED_ROM: RomRegion = RomRegion {
    size: 0x9000, // 36KB
    entries: &[
        RomEntry {
            name: "2084_rom_1b_3005-13.e4",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0x66c7d3ef], // same across blue+yellow
        },
        RomEntry {
            name: "2084_rom_2b_3005-14.c4",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x5bc6c614], // same across blue+yellow
        },
        RomEntry {
            name: "2084_rom_3b_3005-15.a4",
            size: 0x1000,
            offset: 0x2000,
            crc32: &[0xe99a82be, 0x67a369bc], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_4b_3005-16.e5",
            size: 0x1000,
            offset: 0x3000,
            crc32: &[0xafb1c561, 0xb0de677a], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_5b_3005-17.c5",
            size: 0x1000,
            offset: 0x4000,
            crc32: &[0x62691e77, 0x24726007], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_6b_3005-18.a5",
            size: 0x1000,
            offset: 0x5000,
            crc32: &[0xbd2c853d, 0x028181a6], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_7b_3005-19.e6",
            size: 0x1000,
            offset: 0x6000,
            crc32: &[0x49ac400c, 0x4dfcceae, 0x8981a43b], // blue, yellow, unpatched
        },
        RomEntry {
            name: "2084_rom_8b_3005-20.c6",
            size: 0x1000,
            offset: 0x7000,
            crc32: &[0x3a96e88c], // same across all variants
        },
        RomEntry {
            name: "2084_rom_9b_3005-21.a6",
            size: 0x1000,
            offset: 0x8000,
            crc32: &[0xb124367b], // same across all variants
        },
    ],
};

/// Fixed program ROMs: 12KB at 0xD000-0xFFFF, three 4KB chips.
pub static ROBOTRON_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x3000, // 12KB
    entries: &[
        RomEntry {
            name: "2084_rom_10b_3005-22.a7",
            size: 0x1000,
            offset: 0x0000,                   // -> 0xD000-0xDFFF
            crc32: &[0x13797024, 0x4a9d5f52], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_11b_3005-23.c7",
            size: 0x1000,
            offset: 0x1000,                   // -> 0xE000-0xEFFF
            crc32: &[0x7e3c1b87, 0x2afc5e7f], // blue, yellow
        },
        RomEntry {
            name: "2084_rom_12b_3005-24.e7",
            size: 0x1000,
            offset: 0x2000,                   // -> 0xF000-0xFFFF
            crc32: &[0x645d543e, 0x45da9202], // blue, yellow
        },
    ],
};

/// Robotron sound ROM: 4KB SC-1 sound board ROM (different from Joust).
/// video_sound_rom_3 (part 767), distinct from Joust's video_sound_rom_4 (part 780).
pub static ROBOTRON_SOUND_ROM: RomRegion = RomRegion {
    size: 0x1000,
    entries: &[RomEntry {
        name: "video_sound_rom_3_std_767.ic12",
        size: 0x1000,
        offset: 0x0000,
        crc32: &[0xc56c1d28],
    }],
};

// ---------------------------------------------------------------------------
// Input definitions
// ---------------------------------------------------------------------------

// Widget PIA Port A — move stick (bits 0-3), starts (bits 4-5), fire up/down (bits 6-7)
pub const INPUT_MOVE_UP: u8 = 0;
pub const INPUT_MOVE_DOWN: u8 = 1;
pub const INPUT_MOVE_LEFT: u8 = 2;
pub const INPUT_MOVE_RIGHT: u8 = 3;
pub const INPUT_P1_START: u8 = 4;
pub const INPUT_P2_START: u8 = 5;
pub const INPUT_FIRE_UP: u8 = 6;
pub const INPUT_FIRE_DOWN: u8 = 7;

// Widget PIA Port B — fire left/right (bits 0-1)
pub const INPUT_FIRE_LEFT: u8 = 8;
pub const INPUT_FIRE_RIGHT: u8 = 9;

// ROM PIA Port A — coin/service inputs (active-high)
pub const INPUT_COIN: u8 = 10; // bit 4 (Left Coin)

/// Typed logical controls. `InputId`s reuse the `INPUT_*` numbering; default
/// bindings mirror the legacy name-matched defaults (move stick = left stick,
/// fire stick = right stick / IJKL).
const ROBOTRON_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_MOVE_UP as u16),
        stable_name: "move_up",
        label: "Move Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP,
    },
    InputControl {
        id: InputId(INPUT_MOVE_DOWN as u16),
        stable_name: "move_down",
        label: "Move Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN,
    },
    InputControl {
        id: InputId(INPUT_MOVE_LEFT as u16),
        stable_name: "move_left",
        label: "Move Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT,
    },
    InputControl {
        id: InputId(INPUT_MOVE_RIGHT as u16),
        stable_name: "move_right",
        label: "Move Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_P1_START as u16),
        stable_name: "p1_start",
        label: "P1 Start",
        kind: InputKind::Start,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_START,
    },
    InputControl {
        id: InputId(INPUT_P2_START as u16),
        stable_name: "p2_start",
        label: "P2 Start",
        kind: InputKind::Start,
        player: Some(2),
        default_bindings: crate::input_defaults::P2_START,
    },
    InputControl {
        id: InputId(INPUT_FIRE_UP as u16),
        stable_name: "fire_up",
        label: "Fire Up",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_UP,
    },
    InputControl {
        id: InputId(INPUT_FIRE_DOWN as u16),
        stable_name: "fire_down",
        label: "Fire Down",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_DOWN,
    },
    InputControl {
        id: InputId(INPUT_FIRE_LEFT as u16),
        stable_name: "fire_left",
        label: "Fire Left",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_LEFT,
    },
    InputControl {
        id: InputId(INPUT_FIRE_RIGHT as u16),
        stable_name: "fire_right",
        label: "Fire Right",
        kind: InputKind::Button,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_FIRE_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_COIN as u16),
        stable_name: "coin",
        label: "Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: crate::input_defaults::COIN,
    },
];

// ---------------------------------------------------------------------------
// RobotronSystem — Williams gen-1 board configured for Robotron 2084 (1982)
// ---------------------------------------------------------------------------

/// The Robotron 2084 game on the shared Williams machine: Robotron's ROMs on
/// the standard board, with every control wired direct (no LS157 mux).
pub struct Robotron;

impl WilliamsGame for Robotron {
    type Inputs = RobotronInputs;
    const MACHINE_ID: &'static str = "robotron";
    const CONTROLS: &'static [InputControl] = ROBOTRON_CONTROLS;

    fn rom_regions() -> [&'static RomRegion; 3] {
        [
            &ROBOTRON_BANKED_ROM,
            &ROBOTRON_PROGRAM_ROM,
            &ROBOTRON_SOUND_ROM,
        ]
    }
}

/// Twin-stick controls: the move stick on Widget PIA Port A bits 0-3, the
/// fire stick split across Port A bits 6-7 (up/down) and Port B bits 0-1
/// (left/right).
#[derive(Saveable, Default)]
#[save_version(1)]
#[save_tlv]
pub struct RobotronInputs {
    /// Bits 0-3: move, bit 4: P1 Start, bit 5: P2 Start, bits 6-7: fire
    /// up/down.
    #[save(id = 1)]
    pub(crate) widget_port_a: u8,
    /// Bits 0-1: fire left/right.
    #[save(id = 2)]
    pub(crate) widget_port_b: u8,
}

impl WilliamsInputs for RobotronInputs {
    fn apply(&self, board: &mut WilliamsBoard) {
        board.widget_pia.set_port_a_input(self.widget_port_a);
        board.widget_pia.set_port_b_input(self.widget_port_b);
    }

    fn handle_input(&mut self, board: &mut WilliamsBoard, event: InputEvent) {
        let InputEvent::Button { id, pressed } = event else {
            return;
        };
        match id.0 as u8 {
            // Move stick → Widget PIA Port A bits 0-3
            INPUT_MOVE_UP => set_bit_active_high(&mut self.widget_port_a, 0, pressed),
            INPUT_MOVE_DOWN => set_bit_active_high(&mut self.widget_port_a, 1, pressed),
            INPUT_MOVE_LEFT => set_bit_active_high(&mut self.widget_port_a, 2, pressed),
            INPUT_MOVE_RIGHT => set_bit_active_high(&mut self.widget_port_a, 3, pressed),
            // Start buttons → Widget PIA Port A bits 4-5
            INPUT_P1_START => set_bit_active_high(&mut self.widget_port_a, 4, pressed),
            INPUT_P2_START => set_bit_active_high(&mut self.widget_port_a, 5, pressed),
            // Fire stick up/down → Widget PIA Port A bits 6-7
            INPUT_FIRE_UP => set_bit_active_high(&mut self.widget_port_a, 6, pressed),
            INPUT_FIRE_DOWN => set_bit_active_high(&mut self.widget_port_a, 7, pressed),
            // Fire stick left/right → Widget PIA Port B bits 0-1
            INPUT_FIRE_LEFT => set_bit_active_high(&mut self.widget_port_b, 0, pressed),
            INPUT_FIRE_RIGHT => set_bit_active_high(&mut self.widget_port_b, 1, pressed),
            // Coin → ROM PIA Port A bit 4 (Left Coin)
            INPUT_COIN => set_bit_active_high(&mut board.rom_pia_input, 4, pressed),
            _ => {}
        }
    }
}

/// Robotron 2084 (Williams, 1982) on the shared Williams gen-1 machine.
pub type RobotronSystem = Williams<Robotron>;

crate::impl_board_delegation!(RobotronSystem, board, board::TIMING);
crate::impl_board_debug_trace!(RobotronSystem, board);

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(RobotronSystem, "robotron", &["robotron"], ROBOTRON_CONTROLS);

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::SaveState;
    use phosphor_core::cpu::CpuStateTrait;

    #[test]
    fn save_load_round_trip() {
        use crate::williams::board::{MainRegion, SoundRegion};

        let mut sys = RobotronSystem::new();

        // Set known board state
        sys.board.write_video_ram(0x100, 0xAA);
        sys.board.main_map.region_data_mut(MainRegion::Palette)[5] = 0x77;
        sys.board.rom_bank = 3;
        sys.board.clock = 50_000;
        sys.board.watchdog_counter = 42;
        sys.board.sound_map.region_data_mut(SoundRegion::Ram)[0x20] = 0xEF;

        // Set Robotron-specific input state
        sys.inputs.widget_port_a = 0x3F;
        sys.inputs.widget_port_b = 0x03;

        // Save
        let data = sys.save_state().expect("save_state should return Some");

        // Capture CPU snapshots for comparison
        let cpu_snap = sys.cpu.snapshot();
        let sound_snap = sys.sound_cpu.snapshot();

        // Mutate everything
        let mut sys2 = RobotronSystem::new();
        sys2.board.write_video_ram(0x100, 0xFF);
        sys2.board.rom_bank = 7;
        sys2.inputs.widget_port_a = 0xFF;
        sys2.inputs.widget_port_b = 0xFF;

        // Load
        sys2.load_state(&data).unwrap();

        // Verify CPU state
        assert_eq!(sys2.cpu.snapshot(), cpu_snap);
        assert_eq!(sys2.sound_cpu.snapshot(), sound_snap);

        // Verify board state
        assert_eq!(sys2.board.read_video_ram(0x100), 0xAA);
        assert_eq!(
            sys2.board.main_map.region_data(MainRegion::Palette)[5],
            0x77
        );
        assert_eq!(sys2.board.rom_bank, 3);
        assert_eq!(sys2.board.clock, 50_000);
        assert_eq!(sys2.board.watchdog_counter, 42);
        assert_eq!(
            sys2.board.sound_map.region_data(SoundRegion::Ram)[0x20],
            0xEF
        );

        // Verify Robotron-specific state
        assert_eq!(sys2.inputs.widget_port_a, 0x3F);
        assert_eq!(sys2.inputs.widget_port_b, 0x03);
    }
}
