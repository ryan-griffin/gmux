#ifndef GMUX_GHOSTTY_BRIDGE_H
#define GMUX_GHOSTTY_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define GMUX_KEY_ACTION_PRESS 0
#define GMUX_KEY_ACTION_REPEAT 1
#define GMUX_KEY_ACTION_RELEASE 2

#define GMUX_PROGRESS_INACTIVE 0
#define GMUX_PROGRESS_DETERMINATE 1
#define GMUX_PROGRESS_ERROR 2
#define GMUX_PROGRESS_INDETERMINATE 3
#define GMUX_PROGRESS_PAUSED 4

#define GMUX_COMPRESSION_UNSUPPORTED 0
#define GMUX_COMPRESSION_PENDING 1
#define GMUX_COMPRESSION_COMPLETE 2

#define GMUX_LINK_MAX_URI_BYTES (16u * 1024)
#define GMUX_LINK_MAX_TARGET_BYTES (256u * 1024)
#define GMUX_LINK_MAX_SPANS 16384u

#define GMUX_UNDERLINE_NONE 0
#define GMUX_UNDERLINE_SINGLE 1
#define GMUX_UNDERLINE_DOUBLE 2
#define GMUX_UNDERLINE_CURLY 3
#define GMUX_UNDERLINE_DOTTED 4
#define GMUX_UNDERLINE_DASHED 5

#define GMUX_MOUSE_SHAPE_DEFAULT 0
#define GMUX_MOUSE_SHAPE_CONTEXT_MENU 1
#define GMUX_MOUSE_SHAPE_HELP 2
#define GMUX_MOUSE_SHAPE_POINTER 3
#define GMUX_MOUSE_SHAPE_PROGRESS 4
#define GMUX_MOUSE_SHAPE_WAIT 5
#define GMUX_MOUSE_SHAPE_CELL 6
#define GMUX_MOUSE_SHAPE_CROSSHAIR 7
#define GMUX_MOUSE_SHAPE_TEXT 8
#define GMUX_MOUSE_SHAPE_VERTICAL_TEXT 9
#define GMUX_MOUSE_SHAPE_ALIAS 10
#define GMUX_MOUSE_SHAPE_COPY 11
#define GMUX_MOUSE_SHAPE_MOVE 12
#define GMUX_MOUSE_SHAPE_NO_DROP 13
#define GMUX_MOUSE_SHAPE_NOT_ALLOWED 14
#define GMUX_MOUSE_SHAPE_GRAB 15
#define GMUX_MOUSE_SHAPE_GRABBING 16
#define GMUX_MOUSE_SHAPE_ALL_SCROLL 17
#define GMUX_MOUSE_SHAPE_COL_RESIZE 18
#define GMUX_MOUSE_SHAPE_ROW_RESIZE 19
#define GMUX_MOUSE_SHAPE_N_RESIZE 20
#define GMUX_MOUSE_SHAPE_E_RESIZE 21
#define GMUX_MOUSE_SHAPE_S_RESIZE 22
#define GMUX_MOUSE_SHAPE_W_RESIZE 23
#define GMUX_MOUSE_SHAPE_NE_RESIZE 24
#define GMUX_MOUSE_SHAPE_NW_RESIZE 25
#define GMUX_MOUSE_SHAPE_SE_RESIZE 26
#define GMUX_MOUSE_SHAPE_SW_RESIZE 27
#define GMUX_MOUSE_SHAPE_EW_RESIZE 28
#define GMUX_MOUSE_SHAPE_NS_RESIZE 29
#define GMUX_MOUSE_SHAPE_NESW_RESIZE 30
#define GMUX_MOUSE_SHAPE_NWSE_RESIZE 31
#define GMUX_MOUSE_SHAPE_ZOOM_IN 32
#define GMUX_MOUSE_SHAPE_ZOOM_OUT 33

#define GMUX_DECORATION_UNDERLINE_MASK 7
#define GMUX_DECORATION_OVERLINE 8
#define GMUX_DECORATION_UNDERLINE_COLOR 16
#define GMUX_DECORATION_EXPLICIT_BACKGROUND 32

#define GMUX_CELL_BLINK 8

// Pinned Ghostty page.grapheme_max_len is 64 suffix codepoints.
#define GMUX_GRAPHEME_MAX_CODEPOINTS 65u
#define GMUX_GRAPHEME_MAX_BYTES (GMUX_GRAPHEME_MAX_CODEPOINTS * 4u)

// Source of truth for the Gmux C/Rust ABI. Keep upstream Ghostty types in the
// implementation; build.rs generates Rust declarations and layout checks here.
typedef struct {
    const uint8_t *text;
    size_t text_len;
    uint8_t fg[3];
    uint8_t bg[3];
    uint8_t flags; // bold, italic, faint, blink, strike, invisible, wide tail/head
    uint8_t decoration; // underline style (bits 0-2), overline (3), underline color (4)
    uint8_t underline_color[3];
} GmuxCell;
// Borrowed only for this call. False aborts extraction without cleaning dirty rows.
typedef bool (*GmuxCellFn)(void *userdata, size_t index, const GmuxCell *cell);

typedef struct {
    uint64_t total;
    uint64_t offset;
    uint64_t len;
} GmuxScrollback;

typedef struct {
    uint16_t cols;
    uint16_t rows;
    uint16_t cursor_x;
    uint16_t cursor_y;
    uint8_t cursor_visible;
    uint8_t cursor_style;
    uint8_t cursor_blink;
    bool cursor_password_input;
    uint8_t mouse_shape; // GMUX_MOUSE_SHAPE_* protocol codes
    uint8_t background[3];
    uint8_t foreground[3];
    uint8_t cursor[3];
    GmuxScrollback scrollback;
} GmuxFrame;

typedef struct GmuxEngine GmuxEngine;
typedef struct GmuxView GmuxView;
// Page and image totals for both screens. Excludes bridge/render/client caches
// and terminal bookkeeping. Prompt counters separately report the bridge index.
// Reading these walks pages without decompressing.
typedef struct {
    bool compression_supported;
    uint64_t pages;
    uint64_t virtual_bytes;
    uint64_t resident_bytes;
    uint64_t compressed_pages;
    uint64_t compressed_bytes;
    uint64_t image_bytes;
    uint64_t prompt_anchors;
    uint64_t prompt_anchor_bytes;
} GmuxMemoryUsage;
// Stable optional size values. Zero is a finite limit, separate from unlimited.
typedef struct { size_t value; bool unlimited; } GmuxRetentionLimit;
typedef struct {
    GmuxRetentionLimit max_bytes, max_lines;
} GmuxRetentionLimits;
bool gmux_engine_checkpoint_stale(GmuxEngine *engine);
bool gmux_engine_checkpoint_cleared(GmuxEngine *engine);
void gmux_engine_checkpoint_captured(GmuxEngine *engine);
void gmux_engine_checkpoint_saved(GmuxEngine *engine);
int gmux_engine_retention(GmuxEngine *engine, const GmuxRetentionLimits *limits);
int gmux_engine_memory_usage(GmuxEngine *engine, GmuxMemoryUsage *out);
int gmux_engine_compression_activity(GmuxEngine *engine, uint64_t *activity);
// One bounded incremental step, serialized with all other terminal access.
int gmux_engine_compress(GmuxEngine *engine, int *result);
typedef struct {
    uint64_t generation;
    uint64_t grid_generation;
    uint64_t origin;
} GmuxHistory;
// Per-frontend rendering, scroll anchors, and selections over one terminal.
typedef struct GmuxViewBudget GmuxViewBudget;
GmuxViewBudget *gmux_engine_view_budget_new(size_t bytes, size_t views);
void gmux_engine_view_budget_free(GmuxViewBudget *budget);
size_t gmux_engine_view_budget_bytes(GmuxViewBudget *budget);
size_t gmux_engine_view_budget_reserved(GmuxViewBudget *budget);
size_t gmux_engine_view_budget_count(GmuxViewBudget *budget);
size_t gmux_engine_view_memory(GmuxView *view);
bool gmux_engine_view_failed(GmuxView *view);
GmuxView *gmux_engine_view_new(GmuxEngine *engine, GmuxViewBudget *budget);
void gmux_engine_view_free(GmuxView *view);
// Inactive subscribers retain presentation state without a frozen render cache.
// Call outside view_enter/view_leave, while the view owns its render cache.
void gmux_engine_view_set_active(GmuxView *view, bool active);
// False leaves both objects unchanged: wrong/detached owner or nested entry.
// On success, pair with leave before terminal mutation or either object is freed.
bool gmux_engine_view_enter(GmuxEngine *engine, GmuxView *view);
void gmux_engine_view_leave(GmuxEngine *engine, GmuxView *view);
void gmux_engine_view_theme(GmuxView *view, const uint8_t *background,
    const uint8_t *foreground, const uint8_t *cursor, const uint8_t *palette, bool dark);
int gmux_engine_view_cursor_blink(GmuxView *view, bool blink);
int gmux_engine_cursor_blink(GmuxEngine *engine, bool blink);
int gmux_engine_view_cursor_style(GmuxView *view, uint8_t style);
// The size owner supplies defaults for shared program queries and resets.
// The view must belong to this engine. Call outside view_enter/view_leave.
int gmux_engine_use_view_appearance(GmuxEngine *engine, GmuxView *view);
typedef struct { int32_t x, y; bool on_curve; } GmuxGlyphPoint;
typedef struct {
    uint64_t revision;
    const GmuxGlyphPoint *points;
    size_t point_count;
    const uint16_t *contours;
    size_t contour_count;
    double pad[4];
    uint32_t codepoint, upm, advance, line_height;
    int32_t ymin;
    uint8_t width, size, horizontal, vertical;
    bool declared_extent;
} GmuxGlyph;
typedef void (*GmuxGlyphFn)(void *userdata, const GmuxGlyph *glyph);
typedef void (*GmuxGlyphHoldFn)(void *userdata, const GmuxEngine *engine, bool held);
uint64_t gmux_engine_glyphs(const GmuxEngine *engine, uint64_t known, void *userdata, GmuxGlyphFn callback);
void gmux_engine_glyph_hold_callback(GmuxEngine *engine, GmuxGlyphHoldFn callback);

typedef struct { const uint8_t *ptr; size_t len; } GmuxText;

#define GMUX_GRAPHICS_MAX_PIXEL_BYTES (32 * 1024 * 1024)
#define GMUX_GRAPHICS_MAX_PLACEMENTS 4096
typedef struct {
    uint64_t generation, anchor_runs_stamp;
    uint32_t id;
    int32_t z, cell[2];
    uint32_t offset[2], size[2], source[4], source_subpixels[4], virtual_anchor[4], fit_rows[2];
    uint8_t layer, sizing;
} GmuxImagePlacement;
typedef struct {
    uint32_t width, height;
    uint8_t channels;
    GmuxText pixels;
} GmuxImage;
typedef struct { uint32_t pixels[2], subpixels[2]; } GmuxGraphicsMetrics;
typedef bool (*GmuxImagePlacementFn)(void *userdata, const GmuxImagePlacement *placement,
    const GmuxGraphicsMetrics *metrics);
typedef void (*GmuxVirtualRunFn)(void *userdata, uint32_t image, uint32_t placement,
    uint32_t tag, int32_t row, uint32_t column, uint32_t width);
typedef bool (*GmuxGraphicsSourceFn)(void *userdata, uint32_t id, uint64_t generation);
typedef size_t (*GmuxGraphicsIdsFn)(const void *viewdata, const uint32_t **ids);
typedef void (*GmuxImageChangedFn)(void *userdata, uint32_t image_id);
typedef struct {
    size_t staged_bytes;
    bool held, alternate_screen;
} GmuxGraphicsHold;
typedef bool (*GmuxGraphicsHoldFn)(void *userdata, const GmuxEngine *engine,
    const GmuxView *view, void *viewdata, GmuxGraphicsHold *hold);
int gmux_engine_graphics_enable_local_transfers(GmuxEngine *engine, GmuxText temp_directory);
typedef struct {
    size_t used, limit;
    size_t transfer_bytes, transfer_limit;
    size_t frame_slots, frame_limit;
} GmuxImageBudget;
void gmux_engine_attach_image_budget(GmuxEngine *engine, GmuxImageBudget *budget);
typedef struct GmuxKittyMediaRequest GmuxKittyMediaRequest;
typedef struct GmuxKittyMediaResult GmuxKittyMediaResult;
GmuxKittyMediaRequest *gmux_engine_take_kitty_media(GmuxEngine *engine);
GmuxKittyMediaResult *gmux_engine_read_kitty_media(const GmuxKittyMediaRequest *request);
void gmux_engine_cancel_kitty_media(GmuxKittyMediaRequest *request);
void gmux_engine_free_kitty_media_request(GmuxKittyMediaRequest *request);
void gmux_engine_free_kitty_media_result(GmuxKittyMediaResult *result);
void gmux_engine_complete_kitty_media(GmuxEngine *engine, const GmuxKittyMediaRequest *request,
    GmuxKittyMediaResult *result, uint8_t status);
uint64_t gmux_engine_graphics(const GmuxEngine *engine, uint64_t known,
    GmuxGraphicsMetrics *metrics, void *userdata, GmuxImagePlacementFn callback);
void gmux_engine_graphics_virtual_runs(const GmuxEngine *engine, void *userdata, GmuxVirtualRunFn visit);
bool gmux_engine_graphics_sources(const GmuxEngine *engine, const GmuxView *view, void *userdata,
    GmuxGraphicsSourceFn visit);
bool gmux_engine_image(const GmuxEngine *engine, uint32_t id, uint64_t generation, GmuxImage *image);
void gmux_engine_graphics_tick(GmuxEngine *engine, uint64_t *delay_ms, GmuxGraphicsIdsFn ids,
    GmuxImageChangedFn changed, void *userdata);
void gmux_engine_graphics_hold_callback(GmuxEngine *engine, GmuxGraphicsHoldFn callback);
void gmux_engine_view_graphics_data(GmuxView *view, void *viewdata);
void gmux_engine_view_graphics_size(GmuxView *view, uint32_t width, uint32_t height,
    uint32_t subpixel_width, uint32_t subpixel_height);
bool gmux_engine_view_captured(const GmuxView *view);
// Called synchronously by the owning engine. Data is borrowed for the call.
typedef void (*GmuxEventFn)(void *userdata, int kind, const uint8_t *data, size_t len);
// Event kind 9. Zero keeps the current dimension.
typedef struct { uint16_t cols, rows; } GmuxResizeEvent;
typedef struct {
    const uint8_t *title, *body;
    size_t title_len, body_len;
} GmuxNotificationEvent;
// Event kind 7. Stable codes, independent of upstream enum representation.
typedef struct {
    uint8_t state; // 0 idle, 1 working, 2 done, 3 blocked, 4 error, 5 clear
    uint8_t kind; // 0 absent, 1 permission, 2 question, 3 auth
    int8_t progress; // -1 absent, otherwise 0..100
    GmuxText id, app, title, message;
} GmuxProgramStatusEvent;
// Event kind 5. Strings are borrowed for the synchronous event callback.
typedef struct {
    uint8_t kind; // 1 prompt, 2 input, 3 output, 4 command end
    bool has_exit_code;
    int32_t exit_code;
    const uint8_t *command;
    size_t command_len;
} GmuxCommandEvent;
#define GMUX_CLIPBOARD_STANDARD 0
#define GMUX_CLIPBOARD_PRIMARY 1
#define GMUX_CLIPBOARD_SUCCESS 0
#define GMUX_CLIPBOARD_BUSY 1
#define GMUX_CLIPBOARD_INVALID 2
#define GMUX_CLIPBOARD_UNSUPPORTED 3
#define GMUX_CLIPBOARD_MAX_BYTES (4 * 1024 * 1024)
#define GMUX_CLIPBOARD_MAX_CONTENTS 4
typedef struct { GmuxText mime, data; } GmuxClipboardContent;
// Synchronous admission of the complete borrowed array. Copy before success.
// Zero contents clears; an entry with zero data bytes offers an empty value.
typedef int (*GmuxClipboardFn)(void *userdata, uint8_t destination,
    const GmuxClipboardContent *contents, size_t count);
void gmux_engine_clipboard_callback(GmuxEngine *engine, GmuxClipboardFn callback);
// Read metadata is borrowed only for admission. An id of zero checks capacity
// without copying; the second call publishes the native-owned deferred ID.
typedef struct {
    uint64_t id;
    uint8_t destination;
    bool list, granted;
    const GmuxText *mimes;
    size_t count;
    GmuxText name;
} GmuxClipboardRead;
typedef int (*GmuxClipboardReadFn)(void *userdata, const GmuxClipboardRead *read);
void gmux_engine_read_callback(GmuxEngine *engine, GmuxClipboardReadFn callback);
uint64_t gmux_engine_read_pending(GmuxEngine *engine);
int gmux_engine_read_complete(GmuxEngine *engine, uint64_t id, uint8_t result,
    const GmuxClipboardContent *contents, size_t count, const GmuxText *available, size_t targets);
int gmux_engine_read_step(GmuxEngine *engine, bool *done);
void gmux_engine_read_discard(GmuxEngine *engine);
void gmux_engine_grants_clear(GmuxEngine *engine);
int gmux_engine_user_paste(GmuxEngine *engine, uint8_t destination, const GmuxText *mimes, size_t count);
// Stops after a deferred callback. Only consumed bytes update the terminal.
bool gmux_engine_feed(GmuxEngine *engine, const uint8_t *data, size_t len, size_t *consumed);
// Called synchronously; true accepts all borrowed bytes, false aborts formatting.
typedef bool (*GmuxWriterFn)(void *userdata, const uint8_t *data, size_t len);

GmuxEngine *gmux_engine_new(void *userdata, GmuxEventFn callback);
void gmux_engine_set_visible(GmuxEngine *engine, bool visible);
void gmux_engine_free(GmuxEngine *engine);
// Serialized terminal state, distinct from the viewport snapshot below.
int gmux_engine_checkpoint(GmuxEngine *engine, GmuxWriterFn write, void *userdata,
    bool include_images, bool *has_images);
#define GMUX_MAX_GRID_AXIS 1000
#define GMUX_MAX_GRID_CELLS 131072
int gmux_engine_restore(const uint8_t *data, size_t len, const GmuxRetentionLimits *limits,
    void *userdata, GmuxEventFn callback, GmuxEngine **out, uint16_t *cols, uint16_t *rows);
int gmux_engine_prepare_shell(GmuxEngine *engine, uint32_t cw, uint32_t ch);
// The current synchronized-output hold, or 0. Until it ends, history size and rows
// describe the frame published at its start. Rows pruned since then can't be read.
// Check that history is readable before each batch of rows.
uint64_t gmux_engine_hold(const GmuxEngine *engine);
bool gmux_engine_history_readable(GmuxEngine *engine);
// Rows pruned above the first row of the published frame and of the live terminal.
// Pruning is counted from the first hold, so only differences are meaningful.
void gmux_engine_history_origin(GmuxEngine *engine, uint64_t *published, uint64_t *live);
int gmux_engine_history_size(GmuxEngine *engine, uint16_t *cols, size_t *rows);
int gmux_engine_history_row(GmuxEngine *engine, uint32_t row, GmuxCellFn write, void *userdata,
    size_t cols, bool *wrapped);
// mode: 0 = cells, 1 = words, 2 = logical lines, 3 = rectangle.
// Clear to begin a new gesture. Bounds are inclusive physical history cells.
int gmux_engine_select_all(GmuxEngine *engine);
int gmux_engine_adjust_selection(GmuxEngine *engine, uint8_t adjustment);
int gmux_engine_select(GmuxEngine *engine, uint16_t sx, uint32_t sy, uint16_t ex, uint32_t ey, uint8_t mode);
void gmux_engine_clear_selection(GmuxEngine *engine);
// Clear primary screen/history at the next VT ground boundary. Reject alternate
// screens so full-screen applications retain their cursor and display state.
int gmux_engine_clear_screen(GmuxEngine *engine);
// The active screen must own both tracked corners. Rectangle bounds normalize
// to top-left/bottom-right using the current grid, including after reflow.
int gmux_engine_selection(GmuxEngine *engine, uint64_t *start, uint64_t *end, bool *rectangle);
typedef struct {
    uint8_t foreground[3], background[3], palette[256][3];
} GmuxCopyColors;
// Formats this view's tracked selection synchronously. A rejecting writer stops
// generation immediately. HTML callers receive the effective terminal colors;
// Ghostty's CSS palette references use these colors, never selection colors.
int gmux_engine_export(GmuxEngine *e, uint64_t start, uint64_t end, bool ansi,
    bool unwrap, GmuxWriterFn write, void *userdata);
int gmux_engine_copy(GmuxEngine *engine, bool html, GmuxWriterFn write,
    void *userdata, GmuxCopyColors *colors);
int gmux_engine_theme(GmuxEngine *engine, const uint8_t *background,
    const uint8_t *foreground, const uint8_t *cursor, const uint8_t *palette, bool dark);
// Drain a complete fixture input using the PTY feed.
static inline bool gmux_engine_write(GmuxEngine *engine, const uint8_t *data, size_t len) {
    bool changed = false;
    while (len) {
        size_t consumed;
        changed |= gmux_engine_feed(engine, data, len, &consumed);
        if (!consumed) break;
        data += consumed;
        len -= consumed;
    }
    return changed;
}
int gmux_engine_cursor_style(GmuxEngine *engine, uint8_t style);
int gmux_engine_resize(GmuxEngine *engine, uint16_t cols, uint16_t rows, uint32_t cw, uint32_t ch,
    uint32_t subpixel_width, uint32_t subpixel_height);
int gmux_engine_snapshot(GmuxEngine *engine, GmuxFrame *frame, bool pty_password_input, GmuxCellFn write, void *userdata, size_t cap, uint8_t *row_flags);
GmuxHistory gmux_engine_history_state(GmuxEngine *engine);
int gmux_engine_styled_rows(GmuxEngine *engine, uint32_t start, size_t rows, GmuxCellFn write, void *userdata, size_t cols, uint8_t *flags);
// Targets first (end == 0), then sorted spans, borrowed for each callback.
typedef void (*GmuxLinkFn)(void *userdata, uint32_t start, uint32_t end,
    uint32_t target, const uint8_t *uri, size_t len);
void gmux_engine_links(GmuxEngine *engine, GmuxLinkFn visit, void *userdata);
uint64_t gmux_engine_links_revision(GmuxEngine *engine);
int gmux_engine_selection_origin(GmuxEngine *engine, uint64_t *origin);
void gmux_engine_scroll(GmuxEngine *engine, intptr_t delta, bool bottom);
void gmux_engine_scroll_to(GmuxEngine *engine, uint64_t row);
// Primary-screen semantic operations; return 1 when no target is available.
int gmux_engine_prompt(GmuxEngine *engine, bool previous);
// target: 0 last completed output (current if unavailable), 1 screen point,
// 2 this view's captured output point.
int gmux_engine_select_output(GmuxEngine *engine, uint8_t target, uint16_t x, uint32_t y);
int gmux_engine_output_anchor(GmuxEngine *engine, uint16_t x, uint32_t y);
bool gmux_engine_cursor_at_prompt(GmuxEngine *engine);
bool gmux_engine_expire_render_hold(GmuxEngine *engine);
bool gmux_engine_held_graphics(const GmuxEngine *engine);
size_t gmux_engine_string(GmuxEngine *engine, int pwd, uint8_t *out, size_t cap);
int gmux_engine_alternate_screen(GmuxEngine *engine);
int gmux_engine_mode(GmuxEngine *engine, int mode);
int gmux_engine_paste(GmuxEngine *engine, const uint8_t *data, size_t len, bool allow_unsafe, bool *rejected);
int gmux_engine_key(GmuxEngine *engine, const char *name, uint16_t physical,
    uint32_t unshifted, uint16_t consumed_mods, uint16_t mods,
    uint8_t action, const char *text, size_t len, uint8_t *out, size_t cap, size_t *written);
size_t gmux_engine_mouse(GmuxEngine *engine, float x, float y, uint32_t cw, uint32_t ch,
    uint32_t subpixel_width, uint32_t subpixel_height,
    int action, int button, uint16_t mods, bool pressed, uint8_t *out, size_t cap);

#endif
