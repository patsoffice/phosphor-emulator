use phosphor_core::core::BusMaster;
use phosphor_core::core::machine::{
    ActionRole, AxisSign, DefaultBinding, Direction, InputControl, InputEvent, InputId, InputKind,
    KeyId, PadAxis, PadButton, PadControl,
};
use phosphor_macros::Saveable;

use crate::rom_loader::{RomEntry, RomRegion};
use crate::set_bit_active_high;
use crate::williams::board::{self, WILLIAMS_SOUND_ROM, WilliamsBoard};
use crate::williams::machine::{Williams, WilliamsGame, WilliamsInputs};

// Re-export decoder PROM under the original name for backward compatibility.
pub use crate::williams::board::WILLIAMS_DECODER_PROM as JOUST_DECODER_PROM;

// ---------------------------------------------------------------------------
// Joust ROM definitions (from MAME williams.cpp)
//
// Three label variants exist: Green (parent "joust"), Yellow ("jousty"),
// Red ("joustr"). Each CRC32 slice lists accepted values across variants.
// The `name` field uses the MAME parent set filename as a fallback.
// ---------------------------------------------------------------------------

/// Banked program ROMs: 36KB at 0x0000-0x8FFF, nine 4KB chips.
/// These overlap video RAM and require ROM banking (register 0xC900).
pub static JOUST_BANKED_ROM: RomRegion = RomRegion {
    size: 0x9000, // 36KB
    entries: &[
        RomEntry {
            name: "joust_rom_1b_3006-13.e4",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0xfe41b2af], // same across all variants
        },
        RomEntry {
            name: "joust_rom_2b_3006-14.c4",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x501c143c], // same across all variants
        },
        RomEntry {
            name: "joust_rom_3b_3006-15.a4",
            size: 0x1000,
            offset: 0x2000,
            crc32: &[0x43f7161d], // same across all variants
        },
        RomEntry {
            name: "joust_rom_4b_3006-16.e5",
            size: 0x1000,
            offset: 0x3000,
            crc32: &[0xdb5571b6, 0xab347170], // green+yellow, red
        },
        RomEntry {
            name: "joust_rom_5b_3006-17.c5",
            size: 0x1000,
            offset: 0x4000,
            crc32: &[0xc686bb6b], // same across all variants
        },
        RomEntry {
            name: "joust_rom_6b_3006-18.a5",
            size: 0x1000,
            offset: 0x5000,
            crc32: &[0xfac5f2cf, 0x3d9a6fac], // green+yellow, red
        },
        RomEntry {
            name: "joust_rom_7b_3006-19.e6",
            size: 0x1000,
            offset: 0x6000,
            crc32: &[0x81418240, 0xe6f439c4, 0x0a70b3d1], // green, yellow, red
        },
        RomEntry {
            name: "joust_rom_8b_3006-20.c6",
            size: 0x1000,
            offset: 0x7000,
            crc32: &[0xba5359ba, 0xa7f01504], // green+yellow, red
        },
        RomEntry {
            name: "joust_rom_9b_3006-21.a6",
            size: 0x1000,
            offset: 0x8000,
            crc32: &[0x39643147, 0x978687ad], // green+yellow, red
        },
    ],
};

/// Fixed program ROMs: 12KB at 0xD000-0xFFFF, three 4KB chips.
pub static JOUST_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x3000, // 12KB
    entries: &[
        RomEntry {
            name: "joust_rom_10b_3006-22.a7",
            size: 0x1000,
            offset: 0x0000,                               // -> 0xD000-0xDFFF
            crc32: &[0x3f1c4f89, 0x2039014a, 0xc0c6e52a], // green, yellow, red
        },
        RomEntry {
            name: "joust_rom_11b_3006-23.c7",
            size: 0x1000,
            offset: 0x1000,                   // -> 0xE000-0xEFFF
            crc32: &[0xea48b359, 0xab11bcf9], // green+yellow, red
        },
        RomEntry {
            name: "joust_rom_12b_3006-24.e7",
            size: 0x1000,
            offset: 0x2000,                   // -> 0xF000-0xFFFF
            crc32: &[0xc710717b, 0xea14574b], // green+yellow, red
        },
    ],
};

// ---------------------------------------------------------------------------
// Input definitions
// ---------------------------------------------------------------------------

// Widget PIA Port A — player controls via LS157 mux (active-high)
// CB2 output selects P1 (B input, CB2=1) vs P2 (A input, CB2=0).
// Bits 0-3 come from the active mux channel, bits 4-5 are start buttons.
pub const INPUT_P1_LEFT: u8 = 0; // Mux bit 0 when CB2=1
pub const INPUT_P1_RIGHT: u8 = 1; // Mux bit 1 when CB2=1
pub const INPUT_P1_FLAP: u8 = 2; // Mux bit 2 when CB2=1
pub const INPUT_P2_LEFT: u8 = 3; // Mux bit 0 when CB2=0
pub const INPUT_P2_RIGHT: u8 = 4; // Mux bit 1 when CB2=0
pub const INPUT_P2_FLAP: u8 = 5; // Mux bit 2 when CB2=0
pub const INPUT_P1_START: u8 = 6; // Port A bit 5 (direct, active-high)
pub const INPUT_P2_START: u8 = 7; // Port A bit 4 (direct, active-high)

// ROM PIA Port A — coin/service inputs (active-high)
pub const INPUT_COIN: u8 = 8; // bit 4 (Left Coin)

/// Typed logical controls. The `InputId`s reuse the `INPUT_*` numbering so the
/// `handle_input` match and the legacy `set_input` shim share one id space.
/// Default bindings reproduce the historical name-matched defaults.
const JOUST_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_P1_LEFT as u16),
        stable_name: "p1_left",
        label: "P1 Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: &[
            DefaultBinding::Key(KeyId::Left),
            DefaultBinding::Pad(PadControl::Button(PadButton::DPadLeft)),
            DefaultBinding::Pad(PadControl::Axis(PadAxis::LeftX, AxisSign::Negative)),
        ],
    },
    InputControl {
        id: InputId(INPUT_P1_RIGHT as u16),
        stable_name: "p1_right",
        label: "P1 Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: &[
            DefaultBinding::Key(KeyId::Right),
            DefaultBinding::Pad(PadControl::Button(PadButton::DPadRight)),
            DefaultBinding::Pad(PadControl::Axis(PadAxis::LeftX, AxisSign::Positive)),
        ],
    },
    InputControl {
        id: InputId(INPUT_P1_FLAP as u16),
        stable_name: "p1_flap",
        label: "P1 Flap",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(1),
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_P2_LEFT as u16),
        stable_name: "p2_left",
        label: "P2 Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(2),
        default_bindings: &[DefaultBinding::Key(KeyId::A)],
    },
    InputControl {
        id: InputId(INPUT_P2_RIGHT as u16),
        stable_name: "p2_right",
        label: "P2 Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(2),
        default_bindings: &[DefaultBinding::Key(KeyId::D)],
    },
    InputControl {
        id: InputId(INPUT_P2_FLAP as u16),
        stable_name: "p2_flap",
        label: "P2 Flap",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(2),
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_P1_START as u16),
        stable_name: "p1_start",
        label: "P1 Start",
        kind: InputKind::Start,
        player: Some(1),
        default_bindings: &[
            DefaultBinding::Key(KeyId::Num1),
            DefaultBinding::Pad(PadControl::Button(PadButton::Start)),
        ],
    },
    InputControl {
        id: InputId(INPUT_P2_START as u16),
        stable_name: "p2_start",
        label: "P2 Start",
        kind: InputKind::Start,
        player: Some(2),
        default_bindings: &[DefaultBinding::Key(KeyId::Num2)],
    },
    InputControl {
        id: InputId(INPUT_COIN as u16),
        stable_name: "coin",
        label: "Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[
            DefaultBinding::Key(KeyId::Num5),
            DefaultBinding::Pad(PadControl::Button(PadButton::Back)),
        ],
    },
];

// ---------------------------------------------------------------------------
// JoustSystem — Williams gen-1 board configured for Joust (1982)
// ---------------------------------------------------------------------------

/// The Joust game on the shared Williams machine: Joust's ROMs on the standard
/// board, and the LS157 control mux.
pub struct Joust;

impl WilliamsGame for Joust {
    type Inputs = JoustInputs;
    const MACHINE_ID: &'static str = "joust";
    const CONTROLS: &'static [InputControl] = JOUST_CONTROLS;

    fn rom_regions() -> [&'static RomRegion; 3] {
        [&JOUST_BANKED_ROM, &JOUST_PROGRAM_ROM, &WILLIAMS_SOUND_ROM]
    }
}

/// Joust's controls: two players' left, right and flap through an LS157 mux,
/// and the start buttons wired direct.
#[derive(Saveable, Default)]
#[save_version(1)]
#[save_tlv]
pub struct JoustInputs {
    /// Bits 0-2: left, right, flap (mux B input).
    #[save(id = 1)]
    pub(crate) p1_controls: u8,
    /// Bits 0-2: left, right, flap (mux A input).
    #[save(id = 2)]
    pub(crate) p2_controls: u8,
    /// Bit 4: P2 Start, bit 5: P1 Start.
    #[save(id = 3)]
    pub(crate) start_bits: u8,
}

impl JoustInputs {
    /// Update Widget PIA Port A from the LS157 mux.
    ///
    /// The mux select line is the Widget PIA's CB2 output:
    /// - CB2 = 1 (select B): P1 controls on bits 0-3
    /// - CB2 = 0 (select A): P2 controls on bits 0-3
    ///
    /// Start buttons on bits 4-5 are always present (direct wiring).
    fn update_widget_mux(&self, board: &mut WilliamsBoard) {
        let select_p1 = board.widget_pia.cb2_output();
        let mux_bits = if select_p1 {
            self.p1_controls
        } else {
            self.p2_controls
        };
        board
            .widget_pia
            .set_port_a_input(self.start_bits | (mux_bits & 0x0F));
    }
}

impl WilliamsInputs for JoustInputs {
    fn apply(&self, board: &mut WilliamsBoard) {
        self.update_widget_mux(board);
    }

    /// CB2 can change on any cycle, so the mux follows it every cycle.
    #[inline]
    fn begin_cycle(&self, board: &mut WilliamsBoard) {
        self.update_widget_mux(board);
    }

    /// And again ahead of a main-CPU read of the Widget PIA.
    #[inline]
    fn before_read(&self, board: &mut WilliamsBoard, master: BusMaster, addr: u16) {
        if master != BusMaster::Cpu(1) && (0xC804..=0xC807).contains(&addr) {
            self.update_widget_mux(board);
        }
    }

    fn handle_input(&mut self, board: &mut WilliamsBoard, event: InputEvent) {
        let InputEvent::Button { id, pressed } = event else {
            return;
        };
        match id.0 as u8 {
            // Player controls go into separate P1/P2 registers.
            // The LS157 mux selects which register appears on Widget PIA
            // Port A bits 0-3 based on CB2 output.
            INPUT_P1_LEFT => set_bit_active_high(&mut self.p1_controls, 0, pressed),
            INPUT_P1_RIGHT => set_bit_active_high(&mut self.p1_controls, 1, pressed),
            INPUT_P1_FLAP => set_bit_active_high(&mut self.p1_controls, 2, pressed),
            INPUT_P2_LEFT => set_bit_active_high(&mut self.p2_controls, 0, pressed),
            INPUT_P2_RIGHT => set_bit_active_high(&mut self.p2_controls, 1, pressed),
            INPUT_P2_FLAP => set_bit_active_high(&mut self.p2_controls, 2, pressed),
            // Start buttons are wired directly to Port A (not muxed)
            INPUT_P1_START => set_bit_active_high(&mut self.start_bits, 5, pressed),
            INPUT_P2_START => set_bit_active_high(&mut self.start_bits, 4, pressed),
            // Coin goes to ROM PIA Port A bit 4 (Left Coin)
            INPUT_COIN => set_bit_active_high(&mut board.rom_pia_input, 4, pressed),
            _ => {}
        }
    }
}

/// Joust (Williams, 1982) on the shared Williams gen-1 machine.
pub type JoustSystem = Williams<Joust>;

crate::impl_board_delegation!(JoustSystem, board, board::TIMING);
crate::impl_board_debug_trace!(JoustSystem, board);

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(JoustSystem, "joust", &["joust"], JOUST_CONTROLS);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::{InputConfigurable, SaveState};
    use phosphor_core::cpu::CpuStateTrait;

    #[test]
    fn save_load_round_trip() {
        use crate::williams::board::{MainRegion, SoundRegion};

        let mut sys = JoustSystem::new();

        // Set known board state
        sys.board.write_video_ram(0x100, 0xAA);
        sys.board.main_map.region_data_mut(MainRegion::Palette)[5] = 0x77;
        sys.board.rom_bank = 3;
        sys.board.clock = 50_000;
        sys.board.watchdog_counter = 42;
        sys.board.sound_map.region_data_mut(SoundRegion::Ram)[0x20] = 0xEF;

        // Set Joust-specific input state
        sys.inputs.p1_controls = 0x05;
        sys.inputs.p2_controls = 0x03;
        sys.inputs.start_bits = 0x30;

        // Save
        let data = sys.save_state().expect("save_state should return Some");

        // Capture CPU snapshots for comparison
        let cpu_snap = sys.cpu.snapshot();
        let sound_snap = sys.sound_cpu.snapshot();

        // Mutate everything
        let mut sys2 = JoustSystem::new();
        sys2.board.write_video_ram(0x100, 0xFF);
        sys2.board.rom_bank = 7;
        sys2.inputs.p1_controls = 0xFF;
        sys2.inputs.p2_controls = 0xFF;
        sys2.inputs.start_bits = 0xFF;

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

        // Verify Joust-specific state
        assert_eq!(sys2.inputs.p1_controls, 0x05);
        assert_eq!(sys2.inputs.p2_controls, 0x03);
        assert_eq!(sys2.inputs.start_bits, 0x30);
    }

    #[test]
    fn handle_input_matches_set_input() {
        // The typed handle_input and the legacy set_input shim must mutate the
        // same hardware register bits.
        let mut typed = JoustSystem::new();
        typed.handle_input(InputEvent::Button {
            id: InputId(INPUT_P1_FLAP as u16),
            pressed: true,
        });

        let mut legacy = JoustSystem::new();
        legacy.handle_input(InputEvent::Button {
            id: InputId((INPUT_P1_FLAP) as u16),
            pressed: true,
        });

        assert_eq!(typed.inputs.p1_controls, 0b100);
        assert_eq!(typed.inputs.p1_controls, legacy.inputs.p1_controls);

        // Release clears the bit again.
        typed.handle_input(InputEvent::Button {
            id: InputId(INPUT_P1_FLAP as u16),
            pressed: false,
        });
        assert_eq!(typed.inputs.p1_controls, 0);
    }

    #[test]
    fn input_controls_exposed_with_stable_names() {
        let sys = JoustSystem::new();
        let controls = sys.input_controls();
        assert_eq!(controls.len(), 9); // 8 player buttons + coin
        assert!(controls.iter().any(|c| c.stable_name == "p1_flap"));
        assert!(controls.iter().any(|c| c.stable_name == "coin"));
    }
}
