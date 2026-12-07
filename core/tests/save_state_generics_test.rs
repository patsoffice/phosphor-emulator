//! The Saveable derive on generic structs: what a wrapper such as
//! `System1<C: System1Cartridge>` needs to derive rather than be stamped out
//! once per game by a `macro_rules!`.
//!
//! Bounds are inferred only where a type parameter is handed to
//! `Saveable::save_state`, so most of what these tests check is that each shape
//! compiles at all. Where the bytes matter, a generic struct is compared with a
//! concrete twin written out by hand: making a struct generic must not change
//! its wire.

use std::marker::PhantomData;

use phosphor_core::core::save_state::{Saveable, StateReader, StateWriter};
use phosphor_macros::Saveable;

fn bytes(value: &impl Saveable) -> Vec<u8> {
    let mut w = StateWriter::new();
    value.save_state(&mut w);
    w.into_vec()
}

fn load<T: Saveable>(into: &mut T, data: &[u8]) {
    let mut r = StateReader::new(data);
    into.load_state(&mut r).expect("load");
    assert_eq!(r.remaining(), 0, "the load consumed exactly what was saved");
}

/// A component a cartridge type parameter stands for.
#[derive(Saveable, Default, Debug, PartialEq, Clone, Copy)]
struct Latch {
    value: u16,
    armed: bool,
}

/// The shape of a cartridge trait: a type parameter that also names an
/// associated component.
trait Cartridge {
    type Ports: Saveable + Default + std::fmt::Debug + PartialEq;
}

#[derive(Saveable, Default, Debug, PartialEq)]
struct Trackballs {
    x: u8,
    y: u8,
}

/// A cartridge marker. It is deliberately not `Saveable`: a parameter used
/// only through `PhantomData` or an associated type must not be bounded.
#[derive(Default, Debug, PartialEq)]
struct Marble;

impl Cartridge for Marble {
    type Ports = Trackballs;
}

// -- Positional ----------------------------------------------------------------

#[derive(Saveable, Default, Debug, PartialEq)]
#[save_version(2)]
struct Board<C> {
    frame: u32,
    cart: C,
    tail: u8,
}

#[derive(Saveable, Default, Debug, PartialEq)]
#[save_version(2)]
struct LatchBoard {
    frame: u32,
    cart: Latch,
    tail: u8,
}

#[test]
fn a_positional_generic_struct_writes_what_its_concrete_twin_does() {
    let latch = Latch {
        value: 0xBEEF,
        armed: true,
    };
    let generic = Board {
        frame: 7,
        cart: latch,
        tail: 3,
    };
    let concrete = LatchBoard {
        frame: 7,
        cart: latch,
        tail: 3,
    };
    let saved = bytes(&generic);
    assert_eq!(
        saved,
        bytes(&concrete),
        "same wire as the hand-written twin"
    );

    let mut back = Board::<Latch>::default();
    load(&mut back, &saved);
    assert_eq!(back, generic);
}

// -- TLV -----------------------------------------------------------------------

/// Every delegating shape a parameter can take: bare, boxed, in an array, and
/// optional.
#[derive(Saveable, Default, Debug, PartialEq)]
#[save_version(1)]
#[save_tlv]
struct Shapes<C> {
    #[save(id = 1)]
    bare: C,
    #[save(id = 2)]
    boxed: Box<C>,
    #[save(id = 3)]
    pair: [C; 2],
    #[save(id = 4)]
    fitted: Option<C>,
    #[save(id = 5)]
    count: u8,
}

#[derive(Saveable, Default, Debug, PartialEq)]
#[save_version(1)]
#[save_tlv]
struct LatchShapes {
    #[save(id = 1)]
    bare: Latch,
    #[save(id = 2)]
    boxed: Box<Latch>,
    #[save(id = 3)]
    pair: [Latch; 2],
    #[save(id = 4)]
    fitted: Option<Latch>,
    #[save(id = 5)]
    count: u8,
}

#[test]
fn a_tlv_generic_struct_handles_box_array_and_option_like_its_twin() {
    let at = |value| Latch { value, armed: true };
    let generic = Shapes {
        bare: at(1),
        boxed: Box::new(at(2)),
        pair: [at(3), at(4)],
        fitted: Some(at(5)),
        count: 9,
    };
    let concrete = LatchShapes {
        bare: at(1),
        boxed: Box::new(at(2)),
        pair: [at(3), at(4)],
        fitted: Some(at(5)),
        count: 9,
    };
    let saved = bytes(&generic);
    assert_eq!(saved, bytes(&concrete));

    let mut back = Shapes::<Latch> {
        fitted: Some(Latch::default()),
        ..Default::default()
    };
    load(&mut back, &saved);
    assert_eq!(back, generic);
}

// -- Associated types ------------------------------------------------------------

/// `C` itself is never saved, only `C::Ports`, so the bound must land on the
/// associated type: `Marble` is not `Saveable` and this still derives.
#[derive(Saveable, Debug, PartialEq)]
#[save_version(1)]
#[save_tlv]
struct Inputs<C: Cartridge> {
    #[save(id = 1)]
    ports: C::Ports,
    #[save(id = 2)]
    strobe: bool,
}

#[test]
fn an_associated_type_field_is_bounded_on_itself_not_on_the_parameter() {
    let inputs = Inputs::<Marble> {
        ports: Trackballs { x: 10, y: 250 },
        strobe: true,
    };
    let mut back = Inputs::<Marble> {
        ports: Trackballs::default(),
        strobe: false,
    };
    load(&mut back, &bytes(&inputs));
    assert_eq!(back, inputs);
}

// -- Const generics --------------------------------------------------------------

/// A const parameter sizes inline arrays and needs no bound at all.
#[derive(Saveable, Debug, PartialEq)]
struct Buffers<const N: usize> {
    bytes: [u8; N],
    words: [u16; N],
}

#[derive(Saveable, Debug, PartialEq)]
struct Buffers3 {
    bytes: [u8; 3],
    words: [u16; 3],
}

#[test]
fn const_generic_arrays_write_like_fixed_ones() {
    let generic = Buffers::<3> {
        bytes: [1, 2, 3],
        words: [0x1111, 0x2222, 0x3333],
    };
    let concrete = Buffers3 {
        bytes: [1, 2, 3],
        words: [0x1111, 0x2222, 0x3333],
    };
    let saved = bytes(&generic);
    assert_eq!(saved, bytes(&concrete));

    let mut back = Buffers::<3> {
        bytes: [0; 3],
        words: [0; 3],
    };
    load(&mut back, &saved);
    assert_eq!(back, generic);
}

// -- Where clauses ---------------------------------------------------------------

/// A struct whose own where clause the impl must carry: without it the impl
/// would not be well formed (`Wrapped<C>` requires `C: Copy`), so compiling is
/// the check.
#[derive(Saveable, Debug, PartialEq)]
struct Wrapped<C>
where
    C: Copy,
{
    cart: C,
}

#[test]
fn a_struct_where_clause_is_kept_beside_the_inferred_bounds() {
    let wrapped = Wrapped {
        cart: Latch {
            value: 5,
            armed: false,
        },
    };
    let mut back = Wrapped {
        cart: Latch::default(),
    };
    load(&mut back, &bytes(&wrapped));
    assert_eq!(back, wrapped);
}

// -- PhantomData -----------------------------------------------------------------

/// A parameter carried only as a marker. `Marble` is not `Saveable`, so this
/// derives only if the marker is neither written nor bounded.
#[derive(Saveable, Debug, PartialEq)]
#[save_version(1)]
struct Tagged<G> {
    frame: u32,
    game: PhantomData<G>,
    latch: Latch,
}

#[derive(Saveable, Debug, PartialEq)]
#[save_version(1)]
struct Untagged {
    frame: u32,
    latch: Latch,
}

/// The same under TLV, where the marker takes no id.
#[derive(Saveable, Debug, PartialEq)]
#[save_version(1)]
#[save_tlv]
struct TaggedTlv<G> {
    #[save(id = 1)]
    frame: u32,
    game: PhantomData<G>,
}

#[derive(Saveable, Debug, PartialEq)]
#[save_version(1)]
#[save_tlv]
struct UntaggedTlv {
    #[save(id = 1)]
    frame: u32,
}

#[test]
fn a_phantom_data_field_writes_nothing_and_takes_no_component_tag() {
    let latch = Latch {
        value: 0x1234,
        armed: true,
    };
    let tagged = Tagged::<Marble> {
        frame: 60,
        game: PhantomData,
        latch,
    };
    let saved = bytes(&tagged);
    assert_eq!(
        saved,
        bytes(&Untagged { frame: 60, latch }),
        "no bytes for the marker, and the latch keeps component tag 1"
    );
    let mut back = Tagged::<Marble> {
        frame: 0,
        game: PhantomData,
        latch: Latch::default(),
    };
    load(&mut back, &saved);
    assert_eq!(back, tagged);

    let tagged = TaggedTlv::<Marble> {
        frame: 60,
        game: PhantomData,
    };
    assert_eq!(
        bytes(&tagged),
        bytes(&UntaggedTlv { frame: 60 }),
        "not counted among the TLV fields either"
    );
}
