//! The `video` tool on a bare System 1 board, and on a board that does not
//! describe its video.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_debugger::{Boot, Engine, Out};

fn bare(machine: &str) -> Engine {
    Engine::new(
        Boot::Bare {
            machine: machine.to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap()
}

fn texts(outs: &[Out]) -> String {
    outs.iter()
        .filter_map(|o| match o {
            Out::Text(t) => Some(t.as_str()),
            Out::Png(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_tables_name_registers_sprites_and_palette_banks() {
    let mut e = bare("marblemadness");
    e.run_frames(2, false).unwrap();
    // Point the active motion-object bank somewhere and scroll the playfield.
    e.write_memory(0, 0x86_0001, &[0x08]).ok();
    let outs = e.video(None, None).unwrap();
    assert!(outs.iter().all(|o| matches!(o, Out::Text(_))));
    let t = texts(&outs);
    assert!(t.contains("video registers:"), "{t}");
    assert!(t.contains("bank select $860001"), "{t}");
    assert!(t.contains("x scroll $800000"), "{t}");
    assert!(t.contains("motion objects (bank"), "{t}");
    assert!(t.contains("#  entry  x"), "a header row: {t}");
    assert!(t.contains("palette banks:"), "{t}");
    assert!(
        t.contains("layers for video {layers: [...]}: playfield, motion_objects, alpha"),
        "{t}"
    );
}

#[test]
fn layers_come_back_as_a_png_with_the_caveat() {
    let mut e = bare("marblemadness");
    e.run_frames(1, false).unwrap();
    let outs = e
        .video(Some(&["playfield".to_string(), "alpha".to_string()]), None)
        .unwrap();
    let png = outs
        .iter()
        .find_map(|o| match o {
            Out::Png(b) => Some(b),
            Out::Text(_) => None,
        })
        .expect("an image");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let t = texts(&outs);
    assert!(
        t.contains("layers playfield, alpha of playfield, motion_objects, alpha"),
        "{t}"
    );
    assert!(t.contains("the registers it was drawn with"), "{t}");

    let err = e.video(Some(&["sprites".to_string()]), None).unwrap_err();
    assert!(err.contains("no layer \"sprites\""), "{err}");
}

#[test]
fn palette_entries_list_and_cap() {
    let mut e = bare("marblemadness");
    // Palette RAM at $B00000: entry $105 = $F0F0.
    e.write_memory(0, 0xB0_020A, &[0xF0, 0xF0]).unwrap();
    let t = texts(&e.video(None, Some((0x104, 3))).unwrap());
    assert!(t.contains("palette $104-$106: raw word, RGB"), "{t}");
    assert!(t.contains("  $105  $F0F0  #00FE00"), "{t}");
    let t = texts(&e.video(None, Some((0, 1000))).unwrap());
    assert!(t.contains("(truncated: 1000 asked, 256 shown"), "{t}");
    assert!(e.video(None, Some((5000, 1))).is_err());
}

#[test]
fn a_board_without_a_video_description_says_so() {
    let mut e = bare("joust");
    let err = e.video(None, None).unwrap_err();
    assert!(err.contains("joust does not describe its video"), "{err}");
}
