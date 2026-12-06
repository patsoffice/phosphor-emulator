//! Video introspection for debuggers: what a board is drawing, as data.
//!
//! A screenshot says what came out; this says why. A board that implements
//! [`VideoDebug`] (reached through
//! [`MachineDebug::debug_video`](crate::core::machine::MachineDebug::debug_video))
//! describes its video state as named tables (registers, its sprite list),
//! lists its palette, and renders the current state with chosen layers only.
//!
//! The trait is generic and the content is the board's: a sprite list's
//! columns on one board are not another's, so tables carry their own column
//! names rather than forcing every board into one schema. A board without it
//! leaves the hook at its `None` default and costs nothing.

/// One named table of video state: a register set, a sprite list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoTable {
    pub title: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Lines that explain the table (what a column means, what was left out).
    pub notes: Vec<String>,
}

impl VideoTable {
    /// A table with `title` and `columns` and no rows yet.
    pub fn new(title: &str, columns: &[&str]) -> Self {
        Self {
            title: title.to_string(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            ..Self::default()
        }
    }
}

/// One palette entry: the word as the hardware stores it, and its color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaletteEntry {
    pub raw: u32,
    pub rgb: (u8, u8, u8),
}

/// A board's video state, for a debugger.
pub trait VideoDebug {
    /// Named tables describing the video state as it stands now.
    fn video_tables(&self) -> Vec<VideoTable>;

    /// The layers [`render_layers`](Self::render_layers) can isolate, back to
    /// front.
    fn video_layers(&self) -> &'static [&'static str];

    /// Render the frame on screen with only `layers` visible, into an RGB24
    /// buffer of the machine's native display size. Pixels no chosen layer
    /// covers are black. An unknown layer name is an error naming the known
    /// ones.
    ///
    /// A board that composites each row at its scanline should render each
    /// row with the registers that row was drawn with, since a game commonly
    /// rewrites them for the next frame during vertical blank. Video RAM is
    /// read as it stands now, so what the game rewrote since the rows were
    /// drawn (tiles, a sprite list, the palette) can still differ from the
    /// screen; the board's documentation says which.
    fn render_layers(&self, layers: &[&str], buffer: &mut [u8]) -> Result<(), String>;

    /// Every palette entry, in index order.
    fn palette(&self) -> Vec<PaletteEntry>;
}
