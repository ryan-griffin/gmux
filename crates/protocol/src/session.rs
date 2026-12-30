use crate::{Cell, Frame};
/// A borrowed viewport. Taking a snapshot does not copy the cell buffer.
pub struct ScreenSnapshot<'a> {
    pub frame: Frame,
    pub cells: &'a [Cell],
    /// OSC 8 targets captured with this frame; empty for cached scroll previews.
    pub hyperlinks: &'a crate::hyperlinks::Hyperlinks,
    /// Opaque token that changes with the map, dimensions or prediction state.
    pub hyperlink_revision: u64,
    /// Images captured with this frame.
    pub graphics: Option<&'a crate::graphics::Graphics>,
    /// Pane-local glyph definitions used by both live and predicted rows.
    pub glyphs: &'a crate::glyphs::Glyphs,
    /// Bit zero marks a soft wrap to the next row.
    pub row_flags: &'a [u8],
    pub revision: u64,
    /// Changes when text, wide-cell layout, or soft wraps may differ.
    pub text_revision: u64,
}

#[derive(Default)]
pub struct SessionUpdate {
    pub changed: bool,
    /// The process exited without leaving a result, so its pane goes away.
    pub closed: bool,
    pub directory_changed: bool,
    pub git_changed: bool,
    pub progress_changed: bool,
    pub program_status_changed: bool,
    pub graphics_changed: Vec<u32>,
    pub window_resize: Option<(u16, u16)>,
    pub unread: Option<bool>,
    pub errors: Vec<String>,
    pub notifications: Vec<crate::transport::Notification>,
}
