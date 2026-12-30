#define _POSIX_C_SOURCE 200809L
#include "ghostty_bridge.h"
#include <linux/input-event-codes.h>
#include <ghostty/vt.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "ghostty_links.h"
#include "kitty_png.h"

// Explicit conversion keeps wire values independent of upstream enum ordering.
static uint8_t mouse_shape_code(GhosttyMouseShape shape) {
    switch (shape) {
        case GHOSTTY_MOUSE_SHAPE_DEFAULT: return GMUX_MOUSE_SHAPE_DEFAULT;
        case GHOSTTY_MOUSE_SHAPE_CONTEXT_MENU: return GMUX_MOUSE_SHAPE_CONTEXT_MENU;
        case GHOSTTY_MOUSE_SHAPE_HELP: return GMUX_MOUSE_SHAPE_HELP;
        case GHOSTTY_MOUSE_SHAPE_POINTER: return GMUX_MOUSE_SHAPE_POINTER;
        case GHOSTTY_MOUSE_SHAPE_PROGRESS: return GMUX_MOUSE_SHAPE_PROGRESS;
        case GHOSTTY_MOUSE_SHAPE_WAIT: return GMUX_MOUSE_SHAPE_WAIT;
        case GHOSTTY_MOUSE_SHAPE_CELL: return GMUX_MOUSE_SHAPE_CELL;
        case GHOSTTY_MOUSE_SHAPE_CROSSHAIR: return GMUX_MOUSE_SHAPE_CROSSHAIR;
        case GHOSTTY_MOUSE_SHAPE_TEXT: return GMUX_MOUSE_SHAPE_TEXT;
        case GHOSTTY_MOUSE_SHAPE_VERTICAL_TEXT: return GMUX_MOUSE_SHAPE_VERTICAL_TEXT;
        case GHOSTTY_MOUSE_SHAPE_ALIAS: return GMUX_MOUSE_SHAPE_ALIAS;
        case GHOSTTY_MOUSE_SHAPE_COPY: return GMUX_MOUSE_SHAPE_COPY;
        case GHOSTTY_MOUSE_SHAPE_MOVE: return GMUX_MOUSE_SHAPE_MOVE;
        case GHOSTTY_MOUSE_SHAPE_NO_DROP: return GMUX_MOUSE_SHAPE_NO_DROP;
        case GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED: return GMUX_MOUSE_SHAPE_NOT_ALLOWED;
        case GHOSTTY_MOUSE_SHAPE_GRAB: return GMUX_MOUSE_SHAPE_GRAB;
        case GHOSTTY_MOUSE_SHAPE_GRABBING: return GMUX_MOUSE_SHAPE_GRABBING;
        case GHOSTTY_MOUSE_SHAPE_ALL_SCROLL: return GMUX_MOUSE_SHAPE_ALL_SCROLL;
        case GHOSTTY_MOUSE_SHAPE_COL_RESIZE: return GMUX_MOUSE_SHAPE_COL_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_ROW_RESIZE: return GMUX_MOUSE_SHAPE_ROW_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_N_RESIZE: return GMUX_MOUSE_SHAPE_N_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_E_RESIZE: return GMUX_MOUSE_SHAPE_E_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_S_RESIZE: return GMUX_MOUSE_SHAPE_S_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_W_RESIZE: return GMUX_MOUSE_SHAPE_W_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_NE_RESIZE: return GMUX_MOUSE_SHAPE_NE_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_NW_RESIZE: return GMUX_MOUSE_SHAPE_NW_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_SE_RESIZE: return GMUX_MOUSE_SHAPE_SE_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_SW_RESIZE: return GMUX_MOUSE_SHAPE_SW_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_EW_RESIZE: return GMUX_MOUSE_SHAPE_EW_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_NS_RESIZE: return GMUX_MOUSE_SHAPE_NS_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_NESW_RESIZE: return GMUX_MOUSE_SHAPE_NESW_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_NWSE_RESIZE: return GMUX_MOUSE_SHAPE_NWSE_RESIZE;
        case GHOSTTY_MOUSE_SHAPE_ZOOM_IN: return GMUX_MOUSE_SHAPE_ZOOM_IN;
        case GHOSTTY_MOUSE_SHAPE_ZOOM_OUT: return GMUX_MOUSE_SHAPE_ZOOM_OUT;
        default: return GMUX_MOUSE_SHAPE_TEXT;
    }
}
static uint8_t underline_code(GhosttySgrUnderline style) {
    switch (style) {
        case GHOSTTY_SGR_UNDERLINE_NONE: return GMUX_UNDERLINE_NONE;
        case GHOSTTY_SGR_UNDERLINE_SINGLE: return GMUX_UNDERLINE_SINGLE;
        case GHOSTTY_SGR_UNDERLINE_DOUBLE: return GMUX_UNDERLINE_DOUBLE;
        case GHOSTTY_SGR_UNDERLINE_CURLY: return GMUX_UNDERLINE_CURLY;
        case GHOSTTY_SGR_UNDERLINE_DOTTED: return GMUX_UNDERLINE_DOTTED;
        case GHOSTTY_SGR_UNDERLINE_DASHED: return GMUX_UNDERLINE_DASHED;
        default: return GMUX_UNDERLINE_NONE;
    }
}

static GhosttyColorRgb resolve_color(GhosttyStyleColor color, GhosttyColorRgb fallback,
    const GhosttyRenderStateColors *colors) {
    switch (color.tag) {
        case GHOSTTY_STYLE_COLOR_PALETTE: return colors->palette[color.value.palette];
        case GHOSTTY_STYLE_COLOR_RGB: return color.value.rgb;
        default: return fallback;
    }
}
static inline void cell_style(GmuxCell *cell, const GhosttyStyle *style,
    const GhosttyRenderStateColors *colors, bool explicit_bg) {
    cell->flags = ((style->flags & GHOSTTY_STYLE_FLAG_BOLD) != 0) |
        (((style->flags & GHOSTTY_STYLE_FLAG_ITALIC) != 0) << 1) |
        (((style->flags & GHOSTTY_STYLE_FLAG_FAINT) != 0) << 2) |
        ((style->flags & GHOSTTY_STYLE_FLAG_BLINK) ? GMUX_CELL_BLINK : 0) |
        (((style->flags & GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0) << 4) |
        (((style->flags & GHOSTTY_STYLE_FLAG_INVISIBLE) != 0) << 5);
    cell->decoration = underline_code(GHOSTTY_STYLE_UNDERLINE(*style)) |
        ((style->flags & GHOSTTY_STYLE_FLAG_OVERLINE) ? GMUX_DECORATION_OVERLINE : 0) |
        ((explicit_bg || style->flags & GHOSTTY_STYLE_FLAG_INVERSE) ? GMUX_DECORATION_EXPLICIT_BACKGROUND : 0);
    const GhosttyColorRgb *underline = NULL;
    switch (style->underline_color.tag) {
        case GHOSTTY_STYLE_COLOR_PALETTE:
            underline = &colors->palette[style->underline_color.value.palette]; break;
        case GHOSTTY_STYLE_COLOR_RGB:
            underline = &style->underline_color.value.rgb; break;
        default: break;
    }
    if (underline) {
        cell->decoration |= GMUX_DECORATION_UNDERLINE_COLOR;
        memcpy(cell->underline_color, underline, 3);
    }
}

// Keep libghostty types on this side of the Rust boundary.
typedef struct {
    uint8_t background[3], foreground[3], cursor[3], ansi[16][3];
    uint8_t cursor_style;
    bool dark, cursor_blink;
} Appearance;

typedef struct { uint64_t start, end; } SelectionBounds;
typedef struct {
    SelectionBounds anchor, current;
    uint64_t generation;
    uint8_t mode, valid;
    bool anchor_empty, current_empty;
} SelectionCache;

typedef struct {
    GmuxHistory state;
    GhosttyTrackedGridRef anchor, previous;
    size_t history_rows;
    uint16_t cols, rows;
    GhosttyTerminalScreen screen;
    GhosttyColorRgb foreground, background, palette[256];
    bool reverse;
    uint64_t reset;
    uint64_t text_generation;
} HistoryCache;

// Two distinct cells let us detect a discarded location even when Ghostty
// clamps an erased partial page's tracked references to its first cell.
typedef struct {
    GhosttyTrackedGridRef point, guard;
    uint64_t prompt_id, rewrite;
} OutputAnchor;
// The end of the preceding command's output is kept only when a prompt hook may
// have printed between it and the prompt. It is the last cell of the output, or
// a cell in the first row after it when end_before is set.
typedef struct { GhosttyTrackedGridRef point, end; uint64_t id : 63, end_before : 1; } PromptAnchor;
// The end of the output since the last prompt. An unset end keeps its handle. If
// the cursor returned to the start of a row with text, a hook can overwrite it,
// so remember the first character to notice that.
typedef struct { GhosttyTrackedGridRef point; bool set, before, returned; uint32_t first; } OutputEnd;

struct GmuxEngine {
    GhosttyTerminal terminal;
    GhosttyRenderState render;
    GhosttyTerminalScrollbar scrollbar;
    GhosttyRenderStateRowIterator iterator;
    GhosttyRenderStateRowCells cells;
    GhosttyRenderStateImageIterator images;
    GhosttyKittyGraphicsPlacementIterator placements;
    GhosttyKeyEncoder encoder;
    GhosttyKeyEvent key;
    GhosttyMouseEncoder mouse_encoder;
    GhosttyMouseEvent mouse;
    GmuxEventFn callback;
    GmuxClipboardFn clipboard;
    GmuxClipboardReadFn clipboard_read;
    GmuxGlyphHoldFn glyph_hold;
    GmuxGraphicsHoldFn graphics_hold;
    size_t graphics_staged;
    uint64_t read_id;
    bool feeding, feed_osc, feed_escape, feed_st;
    void *userdata;
    uint32_t cell_width, cell_height, held_cell[2];
    uint32_t cell_subpixels[2], held_cell_subpixels[2];
    bool dark;
    bool held;
    bool held_graphics;
    bool status_reported;
    bool history_pruned;
    bool history_erased;
    bool has_checkpoint;
    uint8_t erase_tail[3];
    uint64_t restored_history;
    GhosttyTrackedGridRef checkpoint_row;
    GhosttyTrackedGridRef selection_start, selection_end, selection_anchor;
    OutputAnchor output_anchor;
    SelectionCache selection_cache;
    bool selection_rectangle;
    GhosttyTerminalScreen selection_screen;
    uint64_t text_generation;
    uint64_t hold_started_ms;
    // Find reads the frame published at the hold's start. The capture has its
    // screen rows. History stays live, and hold_history marks where it ended.
    uint64_t hold_serial;
    GhosttyRenderState hold_render;
    GhosttyTrackedGridRef hold_history;
    GhosttyTerminalScreen hold_screen;
    size_t hold_history_rows, hold_pruned_rows;
    // Rows pruned before the latest hold, counted from the first one.
    uint64_t hold_origin;
    GmuxView *views;
    bool view_held;
    Links links, held_links;
    LinkScratch link_scratch;
    uint64_t link_revision;
    bool clear_pending;
    Appearance appearance, applied;
    int appearance_error;
    HistoryCache history;
    HistoryCache *view_history;
    uint64_t history_reset;
    PromptAnchor *prompts;
    OutputAnchor output, completed_output;
    OutputEnd output_end;
    size_t prompt_head, prompt_count, prompt_capacity;
    uint64_t prompt_sequence, prompt_rewrites;
    bool auxiliary_prompt, output_open, prompt_executed;
    bool defer_kitty_media;
    GmuxKittyMediaRequest *kitty_media;
};

static const GhosttyAllocatorVtable view_vtable;
struct GmuxViewBudget {
    size_t used, links_reserved, limit, count, count_limit;
    GhosttyAllocator allocator;
};
GmuxViewBudget *gmux_engine_view_budget_new(size_t bytes, size_t views) {
    GmuxViewBudget *b = calloc(1, sizeof(*b));
    if (!b) return NULL;
    b->limit=bytes;
    b->count_limit=views;
    // Ghostty retains this allocator's address, not just its ctx and vtable.
    b->allocator=(GhosttyAllocator){.ctx=b, .vtable=&view_vtable};
    return b;
}
void gmux_engine_view_budget_free(GmuxViewBudget *b) { free(b); }
size_t gmux_engine_view_budget_bytes(GmuxViewBudget *b) { return b->used-b->links_reserved; }
size_t gmux_engine_view_budget_reserved(GmuxViewBudget *b) { return b->used; }
size_t gmux_engine_view_budget_count(GmuxViewBudget *b) { return b->count; }
static void *view_alloc(void *ctx, size_t len, uint8_t alignment, uintptr_t ra) {
    (void)ra;
    GmuxViewBudget *b = ctx;
    if (len > b->limit-b->used || alignment >= sizeof(size_t)*8) return NULL;
    size_t align = (size_t)1 << alignment;
    if (align < sizeof(void *)) align=sizeof(void *);
    void *ptr=NULL;
    if (posix_memalign(&ptr, align, len)) return NULL;
    b->used += len;
    return ptr;
}
// Refuse in-place resize/remap so replacement storage is admitted while the
// original allocation is still charged. Ghostty then allocates/copies/frees.
static bool view_resize(void *ctx, void *ptr, size_t len, uint8_t alignment, size_t next, uintptr_t ra) {
    (void)ctx; (void)ptr; (void)len; (void)alignment; (void)next; (void)ra;
    return false;
}
static void *view_remap(void *ctx, void *ptr, size_t len, uint8_t alignment, size_t next, uintptr_t ra) {
    (void)ctx; (void)ptr; (void)len; (void)alignment; (void)next; (void)ra;
    return NULL;
}
static void view_free(void *ctx, void *ptr, size_t len, uint8_t alignment, uintptr_t ra) {
    (void)alignment; (void)ra;
    ((GmuxViewBudget *)ctx)->used -= len;
    free(ptr);
}
static const GhosttyAllocatorVtable view_vtable = {
    .alloc=view_alloc, .resize=view_resize, .remap=view_remap, .free=view_free,
};

struct GmuxView {
    GmuxViewBudget *budget;
    bool failed;
    size_t links_reserved;
    GmuxEngine *owner;
    GmuxView *next;
    GhosttyRenderState render;
    GhosttyTerminalScrollbar scrollbar;
    GhosttyTrackedGridRef viewport, selection_start, selection_end, selection_anchor;
    OutputAnchor output_anchor;
    SelectionCache selection_cache;
    bool selection_rectangle;
    GhosttyTerminalScreen selection_screen;
    Links links;
    void *graphics_data;
    uint32_t graphics_cell[2];
    uint32_t graphics_cell_subpixels[2];
    bool held_used;
    bool captured;
    bool active;
    Appearance appearance;
    HistoryCache history;
};

#include "ghostty_shell.h"

static int apply_appearance(GmuxEngine *e, const Appearance *appearance) {
    // Identical defaults leave Ghostty's incremental row tracking untouched.
    // Updating defaults preserves OSC colors and explicit program cursor styles.
    if (e->applied.cursor_style == UINT8_MAX ||
        memcmp(e->applied.background, appearance->background, 3) ||
        memcmp(e->applied.foreground, appearance->foreground, 3) ||
        memcmp(e->applied.cursor, appearance->cursor, 3) ||
        memcmp(e->applied.ansi, appearance->ansi, sizeof(appearance->ansi))) {
        GhosttyColorRgb bg, fg, cursor, palette[256];
        memcpy(&bg, appearance->background, 3);
        memcpy(&fg, appearance->foreground, 3);
        memcpy(&cursor, appearance->cursor, 3);
        GhosttyResult result = ghostty_terminal_get(e->terminal,
            GHOSTTY_TERMINAL_DATA_COLOR_PALETTE_DEFAULT, palette);
        if (result) return result;
        memcpy(palette, appearance->ansi, sizeof(appearance->ansi));
        if ((result = ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND, &bg)) ||
            (result = ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND, &fg)) ||
            (result = ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_COLOR_CURSOR, &cursor)) ||
            (result = ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_COLOR_PALETTE, palette)))
            return result;
    }
    if (e->applied.cursor_style != appearance->cursor_style) {
        GhosttyCursorStyle style = (GhosttyCursorStyle)appearance->cursor_style;
        GhosttyResult result = ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE, &style);
        if (result) return result;
    }
    if (e->applied.cursor_blink != appearance->cursor_blink) {
        GhosttyResult result = ghostty_terminal_set(e->terminal,
            GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK, &appearance->cursor_blink);
        if (result) return result;
    }
    e->applied = *appearance;
    return 0;
}

static void swap_view(GmuxEngine *e, GmuxView *v) {
#define SWAP(field, type) do { type tmp=e->field; e->field=v->field; v->field=tmp; } while (0)
    SWAP(selection_start, GhosttyTrackedGridRef);
    SWAP(selection_end, GhosttyTrackedGridRef);
    SWAP(selection_anchor, GhosttyTrackedGridRef);
    SWAP(output_anchor, OutputAnchor);
    SWAP(selection_cache, SelectionCache);
    SWAP(selection_rectangle, bool);
    SWAP(selection_screen, GhosttyTerminalScreen);
#undef SWAP
}

static size_t view_link_bytes(GmuxView *v) {
    return v->links.spans_cap*sizeof(LinkSpan) + v->links.targets_cap*sizeof(LinkTarget) + v->links.bytes_cap;
}
size_t gmux_engine_view_memory(GmuxView *v) { return sizeof(*v) + view_link_bytes(v); }
bool gmux_engine_view_failed(GmuxView *v) { return v->failed; }
GmuxView *gmux_engine_view_new(GmuxEngine *e, GmuxViewBudget *budget) {
    if (budget->count >= budget->count_limit) return NULL;
    GmuxView *v = calloc(1, sizeof(*v));
    if (!v) return NULL;
    v->budget=budget; budget->count++;
    v->owner=e; v->next=e->views; e->views=v;
    v->appearance=e->appearance;
    v->active=true;
    return v;
}
static void view_links_free(GmuxView *v) {
    links_free(&v->links);
    v->budget->used -= v->links_reserved;
    v->budget->links_reserved -= v->links_reserved;
    v->links_reserved=0;
}
void gmux_engine_view_set_active(GmuxView *v, bool active) {
    v->active=active;
    if (!active) {
        ghostty_render_state_free(v->render); v->render=NULL;
        v->captured=false;
        ghostty_tracked_grid_ref_free(v->history.anchor); v->history.anchor=NULL;
        ghostty_tracked_grid_ref_free(v->history.previous); v->history.previous=NULL;
        v->history.state.generation=0;
        view_links_free(v);
    }
}
void gmux_engine_view_free(GmuxView *v) {
    if (!v) return;
    if (v->owner) {
        GmuxView **link=&v->owner->views;
        while (*link && *link != v) link=&(*link)->next;
        if (*link) *link=v->next;
    }
    ghostty_tracked_grid_ref_free(v->viewport);
    ghostty_tracked_grid_ref_free(v->selection_start);
    ghostty_tracked_grid_ref_free(v->selection_end);
    ghostty_tracked_grid_ref_free(v->selection_anchor);
    shell_output_clear(&v->output_anchor);
    ghostty_tracked_grid_ref_free(v->history.anchor);
    ghostty_tracked_grid_ref_free(v->history.previous);
    ghostty_render_state_free(v->render);
    view_links_free(v);
    v->budget->count--;
    free(v);
}
extern void ghostty_render_state_gmux_cell_pixels(GhosttyRenderState, uint32_t, uint32_t,
    uint32_t, uint32_t);

void gmux_engine_view_graphics_size(GmuxView *v, uint32_t width, uint32_t height,
        uint32_t subpixel_width, uint32_t subpixel_height) {
    v->graphics_cell[0] = width;
    v->graphics_cell[1] = height;
    v->graphics_cell_subpixels[0] = subpixel_width;
    v->graphics_cell_subpixels[1] = subpixel_height;
}

bool gmux_engine_view_enter(GmuxEngine *e, GmuxView *v) {
    if (v->owner != e || e->view_history) return false;
    gmux_engine_expire_render_hold(e);
    swap_view(e, v);
    e->view_history = &v->history;
    e->appearance_error=apply_appearance(e, &v->appearance);
    v->held_used=e->held && v->captured; e->view_held=e->held;
    if (v->held_used) {
        Links links=e->held_links; e->held_links=v->links; v->links=links;
        GhosttyRenderState render=e->render; e->render=v->render; v->render=render;
        GhosttyTerminalScrollbar scrollbar=e->scrollbar; e->scrollbar=v->scrollbar; v->scrollbar=scrollbar;
    }
    if (!e->held)
        ghostty_render_state_gmux_cell_pixels(e->render, v->graphics_cell[0], v->graphics_cell[1],
            v->graphics_cell_subpixels[0], v->graphics_cell_subpixels[1]);
    GhosttyPointCoordinate point;
    if (v->viewport) {
        // A discarded viewport follows the oldest retained row, while a live
        // viewport keeps its tracked position and bottom-following stays separate.
        gmux_engine_scroll_to(e, ghostty_tracked_grid_ref_point(v->viewport,
            GHOSTTY_POINT_TAG_SCREEN, &point) ? 0 : point.y);
    } else gmux_engine_scroll(e, 0, true);
    return true;
}
void gmux_engine_view_leave(GmuxEngine *e, GmuxView *v) {
    GhosttyTerminalScrollbar bar;
    if (!ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &bar)) {
        if (bar.offset + bar.len >= bar.total) {
            ghostty_tracked_grid_ref_free(v->viewport); v->viewport=NULL;
        } else {
            GhosttyPoint point={.tag=GHOSTTY_POINT_TAG_SCREEN, .value.coordinate={0,bar.offset}};
            if (v->viewport) ghostty_tracked_grid_ref_set(v->viewport, e->terminal, point);
            else ghostty_terminal_grid_ref_track(e->terminal, point, &v->viewport);
        }
    }
    if (v->held_used) {
        Links links=e->held_links; e->held_links=v->links; v->links=links;
        GhosttyRenderState render=e->render; e->render=v->render; v->render=render;
        GhosttyTerminalScrollbar scrollbar=e->scrollbar; e->scrollbar=v->scrollbar; v->scrollbar=scrollbar;
    }
    e->view_held=false;
    e->view_history = NULL;
    // Restore the size owner's defaults before parsing PTY output or answering queries.
    e->appearance_error=apply_appearance(e, &e->appearance);
    swap_view(e, v);
    gmux_engine_scroll(e, 0, true);
}

static const uint64_t RENDER_HOLD_TIMEOUT_MS = 1000;

static uint64_t now_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000 + (uint64_t)now.tv_nsec / 1000000;
}

// Private extension of the pinned libghostty-vt build.
extern uint64_t ghostty_terminal_gmux_glyphs(GhosttyTerminal, uint64_t, void *, GmuxGlyphFn);

uint64_t gmux_engine_glyphs(const GmuxEngine *e, uint64_t known, void *userdata, GmuxGlyphFn callback) {
    return ghostty_terminal_gmux_glyphs(e->terminal, known, userdata, callback);
}

extern void ghostty_terminal_gmux_kitty_media_enable(GhosttyTerminal);
extern void ghostty_terminal_gmux_set_image_budget(GhosttyTerminal, GmuxImageBudget *);
extern GmuxKittyMediaRequest *ghostty_terminal_gmux_kitty_media_take(GhosttyTerminal);
extern GmuxKittyMediaResult *ghostty_terminal_gmux_kitty_media_read(const GmuxKittyMediaRequest *);
extern void ghostty_terminal_gmux_kitty_media_cancel(GmuxKittyMediaRequest *);
extern void ghostty_terminal_gmux_kitty_media_request_free(GmuxKittyMediaRequest *);
extern void ghostty_terminal_gmux_kitty_media_result_free(GmuxKittyMediaResult *);
extern void ghostty_terminal_gmux_kitty_media_complete(GhosttyTerminal,
    const GmuxKittyMediaRequest *, GmuxKittyMediaResult *, uint8_t);

void gmux_engine_attach_image_budget(GmuxEngine *e, GmuxImageBudget *budget) {
    ghostty_terminal_gmux_set_image_budget(e->terminal, budget);
}

int gmux_engine_graphics_enable_local_transfers(GmuxEngine *e, GmuxText temp_directory) {
    const bool enable = true;
    const GhosttyString directory = {.ptr = temp_directory.ptr, .len = temp_directory.len};
    if (ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE, &directory) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE, &enable) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM, &enable)) return -1;
    ghostty_terminal_gmux_kitty_media_enable(e->terminal);
    e->defer_kitty_media = true;
    return 0;
}

GmuxKittyMediaRequest *gmux_engine_take_kitty_media(GmuxEngine *e) {
    GmuxKittyMediaRequest *request = e->kitty_media;
    e->kitty_media = NULL;
    return request;
}

GmuxKittyMediaResult *gmux_engine_read_kitty_media(const GmuxKittyMediaRequest *request) {
    return ghostty_terminal_gmux_kitty_media_read(request);
}

void gmux_engine_cancel_kitty_media(GmuxKittyMediaRequest *request) {
    ghostty_terminal_gmux_kitty_media_cancel(request);
}

void gmux_engine_free_kitty_media_request(GmuxKittyMediaRequest *request) {
    ghostty_terminal_gmux_kitty_media_request_free(request);
}

void gmux_engine_free_kitty_media_result(GmuxKittyMediaResult *result) {
    ghostty_terminal_gmux_kitty_media_result_free(result);
}

void gmux_engine_complete_kitty_media(GmuxEngine *e, const GmuxKittyMediaRequest *request,
        GmuxKittyMediaResult *result, uint8_t status) {
    ghostty_terminal_gmux_kitty_media_complete(e->terminal, request, result, status);
    e->text_generation++;
    if (e->prompt_count || e->output.point || e->completed_output.point) shell_prune(e);
}

static GhosttyKittyGraphics kitty_graphics(const GmuxEngine *e) {
    GhosttyKittyGraphics graphics = NULL;
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS, &graphics);
    return graphics;
}

extern uint8_t ghostty_render_state_gmux_placement_geometry(GhosttyRenderStateImageIterator,
    uint32_t *, uint32_t *, uint64_t *, uint32_t *);
extern void ghostty_render_state_gmux_virtual_runs(GhosttyRenderState, void *, GmuxVirtualRunFn);
void gmux_engine_graphics_virtual_runs(const GmuxEngine *e, void *userdata, GmuxVirtualRunFn visit) {
    ghostty_render_state_gmux_virtual_runs(e->render, userdata, visit);
}

bool gmux_engine_graphics_sources(const GmuxEngine *e, const GmuxView *v, void *userdata,
    GmuxGraphicsSourceFn visit) {
    GhosttyRenderStateImageIterator iterator = e->images;
    if (ghostty_render_state_get(v->render, GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR, &iterator))
        return false;
    uint64_t previous = 0;
    while (ghostty_render_state_image_iterator_next(iterator)) {
        uint64_t generation = 0;
        uint32_t id = 0;
        if (ghostty_render_state_image_get(iterator, GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION,
                &generation) || generation == previous) continue;
        if (ghostty_render_state_image_get(iterator, GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID, &id))
            return false;
        previous = generation;
        if (!visit(userdata, id, generation)) return false;
    }
    return true;
}

uint64_t gmux_engine_graphics(const GmuxEngine *e, uint64_t known,
    GmuxGraphicsMetrics *metrics, void *userdata, GmuxImagePlacementFn callback) {
    GhosttyRenderState render = e->render;
    uint64_t generation = 0;
    uint32_t width = e->held ? e->held_cell[0] : e->cell_width;
    uint32_t height = e->held ? e->held_cell[1] : e->cell_height;
    const uint32_t *subpixels = e->held ? e->held_cell_subpixels : e->cell_subpixels;
    bool same_geometry = metrics->pixels[0] == width && metrics->pixels[1] == height &&
        metrics->subpixels[0] == subpixels[0] && metrics->subpixels[1] == subpixels[1];
    metrics->pixels[0] = width;
    metrics->pixels[1] = height;
    memcpy(metrics->subpixels, subpixels, sizeof(metrics->subpixels));
    if (!width || !height ||
        ghostty_render_state_get(render, GHOSTTY_RENDER_STATE_DATA_IMAGE_PLACEMENTS_GENERATION, &generation) ||
        (generation == known && (same_geometry || !generation))) return generation;

    GhosttyRenderStateImageIterator iterator = e->images;
    if (ghostty_render_state_get(render, GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR, &iterator))
        return 0;
    static const GhosttyRenderStateImageData keys[] = {
        GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID, GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_Z, GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL, GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X, GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH, GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X, GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y,
        GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH, GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT,
    };
    while (ghostty_render_state_image_iterator_next(iterator)) {
        GmuxImagePlacement p = {0};
        GhosttyImageLayer layer;
        void *values[] = {
            &p.id, &p.generation, &p.z, &layer, &p.cell[0], &p.cell[1],
            &p.offset[0], &p.offset[1], &p.size[0], &p.size[1],
            &p.source[0], &p.source[1], &p.source[2], &p.source[3],
        };
        if (ghostty_render_state_image_get_multi(iterator, sizeof(keys) / sizeof(keys[0]),
            keys, values, NULL)) continue;
        switch (layer) {
            case GHOSTTY_IMAGE_LAYER_BELOW_BACKGROUND: p.layer = 0; break;
            case GHOSTTY_IMAGE_LAYER_BELOW_TEXT: p.layer = 1; break;
            case GHOSTTY_IMAGE_LAYER_ABOVE_TEXT: p.layer = 2; break;
            default: continue;
        }
        if (p.size[0] && p.size[1] && p.source[2] && p.source[3]) {
            p.sizing = ghostty_render_state_gmux_placement_geometry(
                iterator, p.source_subpixels, p.virtual_anchor, &p.anchor_runs_stamp, p.fit_rows);
            if (!callback(userdata, &p, metrics)) break;
        }
    }
    return generation;
}

bool gmux_engine_image(const GmuxEngine *e, uint32_t id, uint64_t generation, GmuxImage *out) {
    GhosttyKittyGraphicsImage image = ghostty_kitty_graphics_image(kitty_graphics(e), id);
    if (!image) return false;
    static const GhosttyKittyGraphicsImageData keys[] = {
        GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH,
        GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT,
        GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS,
    };
    uint64_t actual;
    GhosttyKittyImageFormat format;
    GhosttyString pixels;
    void *values[] = { &actual, &out->width, &out->height, &format, &pixels };
    if (ghostty_kitty_graphics_image_get_multi(image, sizeof(keys) / sizeof(keys[0]),
        keys, values, NULL) || actual != generation) return false;
    switch (format) {
        case GHOSTTY_KITTY_IMAGE_FORMAT_GRAY: out->channels = 1; break;
        case GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA: out->channels = 2; break;
        case GHOSTTY_KITTY_IMAGE_FORMAT_RGB: out->channels = 3; break;
        case GHOSTTY_KITTY_IMAGE_FORMAT_RGBA: out->channels = 4; break;
        default: return false;
    }
    out->pixels = (GmuxText){pixels.ptr, pixels.len};
    return true;
}

extern GhosttyResult ghostty_kitty_graphics_gmux_animation_tick(GhosttyKittyGraphics,
    uint64_t, uint64_t *, uint32_t (*)(void *), GmuxImageChangedFn, void *);

typedef struct {
    const GmuxView *view;
    GmuxGraphicsIdsFn get_ids;
    const uint32_t *ids;
    size_t remaining;
    GmuxImageChangedFn changed;
    void *userdata;
} AnimationVisibility;

static uint32_t next_visible_image(void *data) {
    AnimationVisibility *visibility = data;
    while (!visibility->remaining) {
        const GmuxView *view = visibility->view;
        if (!view) return 0;
        visibility->view = view->next;
        if (view->active && !view->failed && view->graphics_data)
            visibility->remaining = visibility->get_ids(view->graphics_data, &visibility->ids);
    }
    visibility->remaining--;
    return *visibility->ids++;
}

static void animation_changed(void *data, uint32_t id) {
    const AnimationVisibility *visibility = data;
    visibility->changed(visibility->userdata, id);
}

void gmux_engine_graphics_tick(GmuxEngine *e, uint64_t *delay_ms, GmuxGraphicsIdsFn ids,
    GmuxImageChangedFn changed, void *userdata) {
    *delay_ms = UINT64_MAX;
    if (e->held) {
        uint64_t end = e->hold_started_ms + RENDER_HOLD_TIMEOUT_MS;
        uint64_t now = now_ms();
        *delay_ms = end > now ? end - now : 1;
        return;
    }
    GhosttyKittyGraphics graphics = kitty_graphics(e);
    uint64_t before = 0, next;
    if (ghostty_kitty_graphics_get(graphics, GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION, &before) || !before)
        return;
    GmuxView *view = e->views;
    while (view && (!view->active || view->failed || !view->graphics_data)) view = view->next;
    if (!view) return;
    AnimationVisibility visibility = {
        .view = view, .get_ids = ids, .changed = changed, .userdata = userdata,
    };
    uint64_t now = now_ms();
    if (ghostty_kitty_graphics_gmux_animation_tick(graphics, now, &next, next_visible_image,
        animation_changed, &visibility) == GHOSTTY_SUCCESS)
        *delay_ms = next > now ? next - now : 1;
}

void gmux_engine_view_graphics_data(GmuxView *v, void *viewdata) {
    v->graphics_data = viewdata;
}

bool gmux_engine_view_captured(const GmuxView *v) {
    return v->captured;
}

void gmux_engine_graphics_hold_callback(GmuxEngine *e, GmuxGraphicsHoldFn callback) {
    e->graphics_hold = callback;
}

void gmux_engine_glyph_hold_callback(GmuxEngine *e, GmuxGlyphHoldFn callback) {
    e->glyph_hold = callback;
}

static void end_render_hold(GmuxEngine *e) {
    if (e->held && e->glyph_hold) e->glyph_hold(e->userdata, e, false);
    if (e->held && !e->feeding && e->graphics_hold) {
        GmuxGraphicsHold graphics = {0};
        e->graphics_hold(e->userdata, e, NULL, NULL, &graphics);
    }
    e->held=false;
    e->held_graphics=false;
    e->links.valid=false;
    links_free(&e->link_scratch.spare);
    links_free(&e->held_links);
    for (GmuxView *v=e->views; v; v=v->next) {
        view_links_free(v);
    }
}

static bool hold_history_point(GmuxEngine *e, GhosttyPointCoordinate *point) {
    // The reference usually shares a page with the screen's first row. Counting back
    // from there avoids walking every page of history.
    GhosttyPoint active = {.tag = GHOSTTY_POINT_TAG_ACTIVE};
    GhosttyGridRef ref = {0}, screen = {0};
    size_t rows = 0;
    if (!ghostty_tracked_grid_ref_snapshot(e->hold_history, &ref) &&
        !ghostty_terminal_grid_ref(e->terminal, active, &screen) &&
        !ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS, &rows) &&
        ref.node == screen.node && ref.y < screen.y) {
        *point = (GhosttyPointCoordinate){.x = ref.x, .y = (uint32_t)(rows - (screen.y - ref.y))};
        return true;
    }
    return !ghostty_tracked_grid_ref_point(e->hold_history, GHOSTTY_POINT_TAG_SCREEN, point);
}

// Count rows pruned since the latest hold started. Fails if its history is gone.
static bool update_pruned_rows(GmuxEngine *e) {
    if (!e->hold_history_rows) return true;
    GhosttyTerminalScreen screen;
    GhosttyPointCoordinate point;
    uint16_t cols = 0;
    if (!e->hold_history ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) ||
        screen != e->hold_screen ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols) ||
        !hold_history_point(e, &point) || point.x + 1 != cols || point.y >= e->hold_history_rows) return false;
    e->hold_pruned_rows = e->hold_history_rows - 1 - point.y;
    return true;
}

static void capture_hold_text(GmuxEngine *e, GhosttyTerminalScreen screen) {
    bool tracked = update_pruned_rows(e);
    size_t kept_rows = e->hold_history_rows - e->hold_pruned_rows;
    e->hold_origin += e->hold_pruned_rows;
    e->hold_serial++;
    e->hold_render = e->render;
    e->hold_screen = screen;
    e->hold_history_rows = e->scrollbar.total - e->scrollbar.len;
    e->hold_pruned_rows = 0;
    uint16_t cols = 0;
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_COLS, &cols);
    if (!e->hold_history_rows || !cols) return;
    // Without new history, the reference is still on its last row.
    if (tracked && kept_rows == e->hold_history_rows) return;
    // Erased history moves references to a row's first cell, so track the last one.
    GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN,
        .value.coordinate = {cols - 1, (uint32_t)(e->hold_history_rows - 1)}};
    if (e->hold_history ? ghostty_tracked_grid_ref_set(e->hold_history, e->terminal, point) :
        ghostty_terminal_grid_ref_track(e->terminal, point, &e->hold_history)) {
        ghostty_tracked_grid_ref_free(e->hold_history); e->hold_history = NULL;
    }
}

static void render_hold(GhosttyTerminal terminal, void *ud, bool held) {
    GmuxEngine *e = ud;
    if (held) {
        // Capture at the exact start of the hold, even if the same PTY chunk
        // contains the next frame. Keep it visible until that frame is complete.
        ghostty_render_state_gmux_cell_pixels(e->render, 0, 0, 0, 0);
        if (ghostty_render_state_update(e->render, terminal)) return;
        // A subscriber that joins mid-hold can reveal placements outside the
        // owner's viewport. It needs a capture in its own geometry.
        GhosttyKittyGraphicsPlacementIterator placements = e->placements;
        bool held_graphics = !ghostty_kitty_graphics_get(kitty_graphics(e),
            GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR, &placements) &&
            ghostty_kitty_graphics_placement_next(placements);
        GhosttyTerminalScreen screen = GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen);
        GmuxGraphicsHold graphics = {
            .held = true,
            .alternate_screen = screen != GHOSTTY_TERMINAL_SCREEN_PRIMARY,
        };
        if (e->graphics_hold) e->graphics_hold(e->userdata, e, NULL, NULL, &graphics);
        if (e->glyph_hold) e->glyph_hold(e->userdata, e, true);
        e->links.valid=false;
        ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &e->scrollbar);
        capture_hold_text(e, screen);
        links_capture(terminal, e->render, e->iterator, &e->held_links, &e->link_scratch, ++e->link_revision, false);
        for (GmuxView *v=e->views; v; v=v->next) {
            if (!v->active || v->failed) continue;
            // Links use the bridge's bounded packed arrays. Reserve their full
            // ceiling before capture; shared engine scratch remains engine-owned.
            size_t links_max=LINK_SPANS_MAX*(sizeof(LinkSpan)+sizeof(LinkTarget))+LINK_BYTES_MAX;
            size_t additional=links_max-v->links_reserved;
            if (additional > v->budget->limit-v->budget->used) {
                v->failed=true;
                continue;
            }
            if (!gmux_engine_view_enter(e, v)) { v->failed=true; continue; }
            v->links_reserved=links_max;
            v->budget->links_reserved += additional;
            v->budget->used += additional;
            v->captured=false;
            if (!v->render) ghostty_render_state_new(&v->budget->allocator, &v->render);
            ghostty_render_state_gmux_cell_pixels(v->render, v->graphics_cell[0], v->graphics_cell[1],
                v->graphics_cell_subpixels[0], v->graphics_cell_subpixels[1]);
            // Reapplying the current default dirties Ghostty's terminal
            // palette without changing OSC overrides. DIRTY_FULL on a render
            // cache only controls extraction; other caches consumed the rows.
            GhosttyColorRgb foreground;
            memcpy(&foreground, e->applied.foreground, 3);
            if (!e->appearance_error && v->render &&
                !ghostty_terminal_set(terminal, GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND, &foreground) &&
                !ghostty_render_state_update(v->render, terminal) &&
                !ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &v->scrollbar)) {
                links_capture(terminal, v->render, e->iterator, &v->links, &e->link_scratch, ++e->link_revision, false);
                v->captured=true;
                if (e->graphics_hold && v->graphics_data &&
                    !e->graphics_hold(e->userdata, e, v, v->graphics_data, &graphics)) v->captured=false;
            } else {
                v->failed=true;
                // An unsuccessful update may leave an incomplete cache.
                ghostty_render_state_free(v->render); v->render=NULL;
            }
            gmux_engine_view_leave(e, v);
            // Keep the ceiling only during capture. A link-free view must not
            // consume 704 KiB of shared admission until the hold ends.
            size_t actual=view_link_bytes(v);
            size_t released=v->links_reserved-actual;
            v->links_reserved=actual;
            v->budget->used -= released;
            v->budget->links_reserved -= released;
        }
        e->hold_started_ms = now_ms();
        e->held_cell[0] = e->cell_width;
        e->held_cell[1] = e->cell_height;
        memcpy(e->held_cell_subpixels, e->cell_subpixels, sizeof(e->held_cell_subpixels));
        e->held_graphics = held_graphics;
        e->graphics_staged += graphics.staged_bytes;
    }
    if (held) e->held=true;
    else end_render_hold(e);
}

bool gmux_engine_expire_render_hold(GmuxEngine *e) {
    if (!e->held || now_ms() - e->hold_started_ms < RENDER_HOLD_TIMEOUT_MS) return false;
    GhosttyTerminalModeConfig mode = {.mode = GHOSTTY_MODE_SYNCHRONIZED_OUTPUT, .value = false};
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_MODE, &mode);
    end_render_hold(e);
    return true;
}

bool gmux_engine_held_graphics(const GmuxEngine *e) {
    return e->held_graphics;
}

static void write_pty(GhosttyTerminal t, void *ud, const uint8_t *data, size_t len) {
    (void)t;
    GmuxEngine *e = ud;
    e->callback(e->userdata, 0, data, len);
}
static bool terminal_size(GhosttyTerminal t, void *ud, GhosttySizeReportSize *out) {
    GmuxEngine *e = ud;
    if (ghostty_terminal_get(t, GHOSTTY_TERMINAL_DATA_COLS, &out->columns) ||
        ghostty_terminal_get(t, GHOSTTY_TERMINAL_DATA_ROWS, &out->rows)) return false;
    out->cell_width = e->cell_width;
    out->cell_height = e->cell_height;
    return true;
}
static GhosttyString xtversion(GhosttyTerminal t, void *ud) {
    (void)t; (void)ud;
    static const uint8_t version[] = "gmux " GMUX_VERSION;
    return (GhosttyString){.ptr = version, .len = sizeof(version) - 1};
}
static bool device_attributes(GhosttyTerminal t, void *ud, GhosttyDeviceAttributes *attrs) {
    (void)t;
    GmuxEngine *e = ud;
    // The write callback is installed only while the pane has an eligible recipient.
    if (!e->clipboard) return false;
    attrs->primary.conformance_level = GHOSTTY_DA_CONFORMANCE_VT220;
    attrs->primary.features[0] = GHOSTTY_DA_FEATURE_ANSI_COLOR;
    attrs->primary.features[1] = GHOSTTY_DA_FEATURE_CLIPBOARD;
    attrs->primary.num_features = 2;
    attrs->secondary.device_type = GHOSTTY_DA_DEVICE_TYPE_VT220;
    return true;
}
static void clipboard_write(GhosttyTerminal t, void *ud, const GhosttyClipboardWrite *write) {
    (void)t;
    // No request or reply pointer may escape this callback.
    if (!write->reply) return;
    GmuxEngine *e = ud;
    GhosttyClipboardWriteReply reply = {
        .size = sizeof(reply), .result = GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED,
    };
    uint8_t destination;
    switch (write->location) {
        case GHOSTTY_CLIPBOARD_LOCATION_STANDARD: destination = GMUX_CLIPBOARD_STANDARD; break;
        case GHOSTTY_CLIPBOARD_LOCATION_PRIMARY: destination = GMUX_CLIPBOARD_PRIMARY; break;
        default: goto done;
    }
    // Accept the whole atomic request, never just one representation of rich
    // clipboard contents. Zero representations means clear, not empty text.
    if (write->contents_len > GMUX_CLIPBOARD_MAX_CONTENTS) goto done;
    GmuxClipboardContent contents[GMUX_CLIPBOARD_MAX_CONTENTS];
    size_t total = 0;
    if (write->contents_len && !write->contents) {
        reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_INVALID_DATA;
        goto done;
    }
    for (size_t i = 0; i < write->contents_len; i++) {
        const GhosttyClipboardContent *content = &write->contents[i];
        if (content->data.len > GMUX_CLIPBOARD_MAX_BYTES - total ||
            (content->data.len && !content->data.ptr) ||
            !content->mime.ptr || !content->mime.len) {
            reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_INVALID_DATA;
            goto done;
        }
        total += content->data.len;
        contents[i] = (GmuxClipboardContent){
            .mime = {content->mime.ptr, content->mime.len},
            .data = {content->data.ptr, content->data.len},
        };
    }
    reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_BUSY;
    if (e->clipboard) {
        switch (e->clipboard(e->userdata, destination, contents, write->contents_len)) {
            case GMUX_CLIPBOARD_SUCCESS: reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS; break;
            case GMUX_CLIPBOARD_INVALID: reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_INVALID_DATA; break;
            case GMUX_CLIPBOARD_UNSUPPORTED: reply.result = GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED; break;
            default: break;
        }
    }
done:
    write->reply(write, &reply);
}
static void clipboard_read(GhosttyTerminal terminal, void *ud, const GhosttyClipboardRead *read) {
    GmuxEngine *e = ud;
    GhosttyClipboardReadReply reply = GHOSTTY_INIT_SIZED(GhosttyClipboardReadReply);
    reply.result = GHOSTTY_CLIPBOARD_READ_RESULT_UNSUPPORTED;
    if (!read->reply) return;
    if (read->location != GHOSTTY_CLIPBOARD_LOCATION_STANDARD && read->location != GHOSTTY_CLIPBOARD_LOCATION_PRIMARY) goto reject;
    reply.result = GHOSTTY_CLIPBOARD_READ_RESULT_BUSY;
    if (!e->clipboard_read || e->read_id || read->mimes_len > 4 || read->name.len > 256) goto reject;
    GmuxText mimes[4];
    for (size_t i = 0; i < read->mimes_len; i++) {
        if (!read->mimes[i].len || read->mimes[i].len > 256) goto reject;
        mimes[i] = (GmuxText){read->mimes[i].ptr, read->mimes[i].len};
    }
    GmuxClipboardRead request = {
        .destination = read->location == GHOSTTY_CLIPBOARD_LOCATION_PRIMARY ? GMUX_CLIPBOARD_PRIMARY : GMUX_CLIPBOARD_STANDARD,
        .mimes = mimes, .count = read->mimes_len, .list = read->list,
        .granted = read->granted, .name = {read->name.ptr, read->name.len},
    };
    int admission = e->clipboard_read(e->userdata, &request);
    if (admission != GMUX_CLIPBOARD_SUCCESS) {
        if (admission == GMUX_CLIPBOARD_UNSUPPORTED) reply.result = GHOSTTY_CLIPBOARD_READ_RESULT_UNSUPPORTED;
        goto reject;
    }
    if (ghostty_terminal_clipboard_read_defer(terminal, read, &e->read_id)) goto reject;
    request.id = e->read_id;
    // Admission was checked synchronously; no state can change between calls.
    e->clipboard_read(e->userdata, &request);
    return;
reject:
    read->reply(read, &reply);
}
void gmux_engine_read_callback(GmuxEngine *e, GmuxClipboardReadFn callback) {
    e->clipboard_read = callback;
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_CLIPBOARD_READ, callback ? clipboard_read : NULL);
}
uint64_t gmux_engine_read_pending(GmuxEngine *e) { return e->read_id; }
int gmux_engine_read_complete(GmuxEngine *e, uint64_t id, uint8_t result,
    const GmuxClipboardContent *contents, size_t count, const GmuxText *available, size_t targets) {
    if (!id || e->read_id != id || count > 4 || targets > 16 || result > 4) return -1;
    GhosttyClipboardContent values[4]; GhosttyString names[16];
    for (size_t i = 0; i < count; i++) values[i] = (GhosttyClipboardContent){
        {contents[i].mime.ptr, contents[i].mime.len}, {contents[i].data.ptr, contents[i].data.len}};
    for (size_t i = 0; i < targets; i++) names[i] = (GhosttyString){available[i].ptr, available[i].len};
    GhosttyClipboardReadReply reply = GHOSTTY_INIT_SIZED(GhosttyClipboardReadReply);
    reply.result = (GhosttyClipboardReadResult)result;
    reply.contents = values; reply.contents_len = count;
    reply.available = names; reply.available_len = targets;
    int rc = ghostty_terminal_clipboard_read_complete(e->terminal, id, &reply);
    if (!rc && result) e->read_id = 0;
    return rc;
}
int gmux_engine_read_step(GmuxEngine *e, bool *done) {
    int rc = ghostty_terminal_clipboard_read_step(e->terminal, e->read_id, done);
    if (!rc && *done) e->read_id = 0;
    return rc;
}
void gmux_engine_read_discard(GmuxEngine *e) {
    if (e->read_id) ghostty_terminal_clipboard_read_discard(e->terminal, e->read_id);
    e->read_id = 0;
}
void gmux_engine_grants_clear(GmuxEngine *e) { ghostty_terminal_clipboard_grants_clear(e->terminal); }

void gmux_engine_clipboard_callback(GmuxEngine *e, GmuxClipboardFn callback) {
    if (e->clipboard == callback) return;
    e->clipboard = callback;
    // With no recipient, the library can skip OSC 52 decoding and refuse rich
    // transactions before buffering their contents. No request is retained.
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
        callback ? clipboard_write : NULL);
}
static void bell(GhosttyTerminal t, void *ud) {
    (void)t;
    GmuxEngine *e = ud;
    const char *message = "Terminal bell";
    e->callback(e->userdata, 1, (const uint8_t *)message, strlen(message));
}
static void title_changed(GhosttyTerminal t, void *ud) {
    (void)t;
    GmuxEngine *e = ud;
    // The new title is available after this callback returns.
    e->callback(e->userdata, 2, NULL, 0);
}
static void pwd_changed(GhosttyTerminal t, void *ud) {
    (void)t;
    GmuxEngine *e = ud;
    e->callback(e->userdata, 3, NULL, 0);
}
static void resize_window(GhosttyTerminal t, void *ud, const GhosttyTerminalResizeWindow *request) {
    (void)t;
    if (request->tag != GHOSTTY_TERMINAL_RESIZE_WINDOW_GRID) return;
    GmuxEngine *e = ud;
    GmuxResizeEvent size = {request->value.grid.columns, request->value.grid.rows};
    e->callback(e->userdata, 9, (const uint8_t *)&size, sizeof(size));
}
static void notify(GhosttyTerminal t, void *ud, const GhosttyTerminalDesktopNotification *n) {
    (void)t;
    GmuxEngine *e = ud;
    GmuxNotificationEvent event = {n->title.ptr, n->body.ptr, n->title.len, n->body.len};
    e->callback(e->userdata, 1, (const uint8_t *)&event, sizeof(event));
}
static void progress_report(GhosttyTerminal t, void *ud, const GhosttyTerminalProgressReport *report) {
    (void)t;
    uint8_t state;
    switch (report->state) {
        case GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE: state = GMUX_PROGRESS_INACTIVE; break;
        case GHOSTTY_TERMINAL_PROGRESS_STATE_SET: state = GMUX_PROGRESS_DETERMINATE; break;
        case GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR: state = GMUX_PROGRESS_ERROR; break;
        case GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE: state = GMUX_PROGRESS_INDETERMINATE; break;
        case GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE: state = GMUX_PROGRESS_PAUSED; break;
        default: return;
    }
    const uint8_t data[] = {state, (uint8_t)report->progress};
    GmuxEngine *e = ud;
    e->status_reported = true;
    e->callback(e->userdata, 4, data, sizeof(data));
}
static bool color_scheme(GhosttyTerminal t, void *ud, GhosttyColorScheme *out) {
    (void)t;
    GmuxEngine *e = ud;
    *out = e->dark ? GHOSTTY_COLOR_SCHEME_DARK : GHOSTTY_COLOR_SCHEME_LIGHT;
    return true;
}
static void program_status(GhosttyTerminal t, void *ud, const GhosttyTerminalProgramStatus *report) {
    (void)t;
    GmuxProgramStatusEvent event = {0};
    switch (report->state) {
        case GHOSTTY_PROGRAM_STATUS_STATE_IDLE: event.state = 0; break;
        case GHOSTTY_PROGRAM_STATUS_STATE_WORKING: event.state = 1; break;
        case GHOSTTY_PROGRAM_STATUS_STATE_DONE: event.state = 2; break;
        case GHOSTTY_PROGRAM_STATUS_STATE_BLOCKED: event.state = 3; break;
        case GHOSTTY_PROGRAM_STATUS_STATE_ERROR: event.state = 4; break;
        case GHOSTTY_PROGRAM_STATUS_STATE_CLEAR: event.state = 5; break;
        default: return;
    }
    switch (report->kind) {
        case GHOSTTY_PROGRAM_STATUS_KIND_PERMISSION: event.kind = 1; break;
        case GHOSTTY_PROGRAM_STATUS_KIND_QUESTION: event.kind = 2; break;
        case GHOSTTY_PROGRAM_STATUS_KIND_AUTH: event.kind = 3; break;
        default: break;
    }
    event.progress = report->progress;
    event.id = (GmuxText){report->id.ptr, report->id.len};
    event.app = (GmuxText){report->app.ptr, report->app.len};
    event.title = (GmuxText){report->title.ptr, report->title.len};
    event.message = (GmuxText){report->message.ptr, report->message.len};
    GmuxEngine *e = ud;
    e->status_reported = true;
    e->callback(e->userdata, 7, (const uint8_t *)&event, sizeof(event));
}
void gmux_engine_free(GmuxEngine *e) {
    if (!e) return;
    if (e->kitty_media) gmux_engine_free_kitty_media_request(e->kitty_media);
    for (GmuxView *v=e->views; v; v=v->next) v->owner=NULL;
    ghostty_tracked_grid_ref_free(e->selection_start);
    ghostty_tracked_grid_ref_free(e->selection_end);
    ghostty_tracked_grid_ref_free(e->selection_anchor);
    shell_output_clear(&e->output_anchor);
    ghostty_tracked_grid_ref_free(e->history.anchor);
    ghostty_tracked_grid_ref_free(e->history.previous);
    ghostty_tracked_grid_ref_free(e->checkpoint_row);
    ghostty_tracked_grid_ref_free(e->hold_history);
    shell_clear(e);
    ghostty_key_event_free(e->key);
    ghostty_mouse_event_free(e->mouse);
    ghostty_mouse_encoder_free(e->mouse_encoder);
    ghostty_key_encoder_free(e->encoder);
    ghostty_render_state_row_cells_free(e->cells);
    ghostty_render_state_image_iterator_free(e->images);
    ghostty_kitty_graphics_placement_iterator_free(e->placements);
    ghostty_render_state_row_iterator_free(e->iterator);
    ghostty_render_state_free(e->render);
    ghostty_terminal_free(e->terminal);
    links_free(&e->links);
    links_free(&e->held_links);
    links_scratch_free(&e->link_scratch);
    free(e);
}
void gmux_engine_set_visible(GmuxEngine *e, bool visible) {
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_VISIBLE, &visible);
}

static GmuxEngine *engine_new(GhosttyTerminal terminal, void *ud, GmuxEventFn cb) {
    GmuxEngine *e = calloc(1, sizeof(*e));
    if (!e) {
        ghostty_terminal_free(terminal);
        return NULL;
    }
    e->terminal = terminal;
    e->userdata = ud;
    e->callback = cb;
    e->text_generation = 1;
    e->applied.cursor_style = UINT8_MAX;
    const bool visible = false;
    if (ghostty_terminal_set(terminal, GHOSTTY_TERMINAL_OPT_VISIBLE, &visible) ||
        ghostty_render_state_new(NULL, &e->render) ||
        ghostty_render_state_row_iterator_new(NULL, &e->iterator) ||
        ghostty_render_state_row_cells_new(NULL, &e->cells) ||
        ghostty_render_state_image_iterator_new(NULL, &e->images) ||
        ghostty_kitty_graphics_placement_iterator_new(NULL, &e->placements) ||
        ghostty_key_encoder_new(NULL, &e->encoder) ||
        ghostty_key_event_new(NULL, &e->key) ||
        ghostty_mouse_encoder_new(NULL, &e->mouse_encoder) ||
        ghostty_mouse_event_new(NULL, &e->mouse)) {
        gmux_engine_free(e); return NULL;
    }
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_USERDATA, e);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_WRITE_PTY, write_pty);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_BELL, bell);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_TITLE_CHANGED, title_changed);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_PWD_CHANGED, pwd_changed);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION, notify);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_COLOR_SCHEME, color_scheme);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_RENDER_HOLD, render_hold);
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT, progress_report);
    const bool glyph_protocol = true;
    const uint64_t image_limit = GMUX_GRAPHICS_MAX_PIXEL_BYTES;
    if (ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT, &image_limit) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_GLYPH_PROTOCOL, &glyph_protocol) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS, program_status) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT, semantic_prompt) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_RESET, shell_reset)) {
        gmux_engine_free(e); return NULL;
    }
    static const uint8_t terminfo[] = "xterm-256color";
    GhosttyString terminfo_name = {.ptr = terminfo, .len = sizeof(terminfo) - 1};
    if (ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_SIZE, terminal_size) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_RESIZE_WINDOW, resize_window) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_XTVERSION, xtversion) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES, device_attributes) ||
        ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_TERMINFO_NAME, &terminfo_name)) {
        gmux_engine_free(e); return NULL;
    }
    size_t clipboard_max = GMUX_CLIPBOARD_MAX_BYTES;
    if (ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE_MAX_BYTES,
        &clipboard_max)) { gmux_engine_free(e); return NULL; }
    return e;
}

GmuxEngine *gmux_engine_new(void *ud, GmuxEventFn cb) {
    GhosttyTerminal terminal = NULL;
    if (gmux_kitty_png_init() || ghostty_terminal_new(NULL, &terminal, 80, 24)) return NULL;
    return engine_new(terminal, ud, cb);
}

static int terminal_retention(GhosttyTerminal terminal, const GmuxRetentionLimits *limits) {
    // SIZE_MAX is unlimited; NULL restores the library defaults.
    const size_t max_bytes = limits->max_bytes.unlimited ? SIZE_MAX : limits->max_bytes.value;
    const size_t max_lines = limits->max_lines.unlimited ? SIZE_MAX : limits->max_lines.value;
    int result = ghostty_terminal_set(terminal, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, &max_bytes);
    if (!result) result = ghostty_terminal_set(terminal, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, &max_lines);
    return result;
}

static bool retention_in_history(GhosttyTrackedGridRef ref) {
    GhosttyPointCoordinate point;
    return ref && ghostty_tracked_grid_ref_point(ref, GHOSTTY_POINT_TAG_ACTIVE, &point);
}
static void retention_clear_selection(GmuxEngine *e) {
    if (e->selection_screen == GHOSTTY_TERMINAL_SCREEN_PRIMARY &&
        (retention_in_history(e->selection_start) || retention_in_history(e->selection_end) ||
            retention_in_history(e->selection_anchor))) gmux_engine_clear_selection(e);
}
static void retention_clear_output(OutputAnchor *anchor) {
    if (retention_in_history(anchor->point)) shell_output_clear(anchor);
}

static bool primary_history_rows(GhosttyTerminal terminal, size_t *rows) {
    GhosttyTerminalScreen screen;
    return !ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) &&
        screen == GHOSTTY_TERMINAL_SCREEN_PRIMARY &&
        !ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS, rows);
}

// Eviction clamps a discarded reference to the first cell. Track the second cell
// so that losing even the first row is detectable, however it has rewrapped.
static void track_checkpoint(GmuxEngine *e) {
    // Clears count even when a full-screen program leaves no row to track.
    e->has_checkpoint = true;
    ghostty_tracked_grid_ref_free(e->checkpoint_row);
    e->checkpoint_row = NULL;
    GhosttyPoint point = {.tag=GHOSTTY_POINT_TAG_SCREEN, .value.coordinate={1, 0}};
    if (!gmux_engine_alternate_screen(e))
        ghostty_terminal_grid_ref_track(e->terminal, point, &e->checkpoint_row);
}

static void track_restored(GmuxEngine *e) {
    size_t rows;
    e->history_pruned = !primary_history_rows(e->terminal, &rows) || rows < e->restored_history;
    track_checkpoint(e);
}

bool gmux_engine_checkpoint_stale(GmuxEngine *e) {
    GhosttyPointCoordinate point;
    return e->history_pruned || e->history_erased || !e->checkpoint_row ||
        ghostty_tracked_grid_ref_point(e->checkpoint_row, GHOSTTY_POINT_TAG_SCREEN, &point) ||
        // Reflow can also move the cell, but never to the first position.
        (point.x == 0 && point.y == 0);
}

// Whether the tracked history was cleared, rather than evicted by later output.
bool gmux_engine_checkpoint_cleared(GmuxEngine *e) { return e->history_erased; }

static bool tracks_erase(GmuxEngine *e) { return e->has_checkpoint && !e->history_erased; }

// Clearing a screen without history discards no rows, so its tracked reference
// survives. Find the CSI 3 J that ends a clear, or a full reset, even when reads
// split it. Return the offset after the first one from an offset, or len + 1.
static size_t next_erase(const GmuxEngine *e, const uint8_t *data, size_t from, size_t len) {
    enum { TAIL = sizeof(e->erase_tail) };
    // Positions count from the start of the tail kept from earlier reads.
    const size_t end = len + TAIL;
#define BYTE(at) ((at) < TAIL ? e->erase_tail[at] : data[(at) - TAIL])
    for (size_t at = from ? from + TAIL : 0; at < end; at++) {
        if (at >= TAIL) {
            const uint8_t *next = memchr(data + at - TAIL, 0x1b, end - at);
            if (!next) break;
            at = (size_t)(next - data) + TAIL;
            // Colored output is dense with ESC. This loop vectorizes.
            enum { BLOCK = 128 };
            if (end - at >= BLOCK + 3) {
                uint8_t found = 0;
                for (size_t i = 0; i < BLOCK; i++)
                    found |= (next[i] == 0x1b) & ((next[i + 1] == 'c') | (next[i + 3] == 'J'));
                if (!found) {
                    at += BLOCK - 1;
                    continue;
                }
            }
        } else if (BYTE(at) != 0x1b) continue;
        if (at + 1 < end && BYTE(at + 1) == 'c') return at + 2 - TAIL;
        if (at + 3 < end && BYTE(at + 1) == '[' && BYTE(at + 2) == '3' && BYTE(at + 3) == 'J')
            return at + 4 - TAIL;
    }
#undef BYTE
    return len + 1;
}

static void track_tail(GmuxEngine *e, const uint8_t *data, size_t len) {
    uint8_t *tail = e->erase_tail;
    size_t fresh = len < sizeof(e->erase_tail) ? len : sizeof(e->erase_tail);
    if (!fresh) return;
    memmove(tail, tail + fresh, sizeof(e->erase_tail) - fresh);
    memcpy(tail + sizeof(e->erase_tail) - fresh, data + len - fresh, fresh);
}

void gmux_engine_checkpoint_captured(GmuxEngine *e) {
    // Keep a failed write retryable while tracking eviction during the write.
    e->history_pruned = true;
    track_checkpoint(e);
}

void gmux_engine_checkpoint_saved(GmuxEngine *e) {
    e->history_pruned = false;
}

int gmux_engine_retention(GmuxEngine *e, const GmuxRetentionLimits *limits) {
    // Validate the complete pair before either setter can discard history.
    if (!limits || (!limits->max_bytes.unlimited && limits->max_bytes.value == SIZE_MAX) ||
        (!limits->max_lines.unlimited && limits->max_lines.value == SIZE_MAX)) return -1;
    if (!limits->max_bytes.unlimited && limits->max_bytes.value == 0) {
        e->history_pruned = true;
        // Byte zero also erases the historical portion of the boundary page.
        // That path clamps erased refs to the first active cell. Discard those
        // references before erasure so they cannot select unrelated live text.
        retention_clear_selection(e);
        retention_clear_output(&e->output_anchor);
        retention_clear_output(&e->output);
        retention_clear_output(&e->completed_output);
        while (e->prompt_count && retention_in_history(shell_prompt(e, 0)->point)) {
            shell_prompt_clear(shell_prompt(e, 0));
            e->prompt_head = (e->prompt_head + 1) % e->prompt_capacity;
            e->prompt_count--;
        }
        for (GmuxView *v = e->views; v; v = v->next) {
            swap_view(e, v);
            retention_clear_selection(e);
            retention_clear_output(&e->output_anchor);
            swap_view(e, v);
        }
    }
    size_t before, after;
    bool known = primary_history_rows(e->terminal, &before);
    int result = terminal_retention(e->terminal, limits);
    if (!known || !primary_history_rows(e->terminal, &after) || after < before)
        e->history_pruned = true;
    // Pruning is terminal activity even without a VT write. Retain tracked
    // references so surviving selections and each view's viewport stay put.
    e->text_generation++;
    shell_prune(e);
    GhosttyRenderStateDirty dirty = GHOSTTY_RENDER_STATE_DIRTY_FULL;
    ghostty_render_state_set(e->render, GHOSTTY_RENDER_STATE_OPT_DIRTY, &dirty);
    for (GmuxView *v = e->views; v; v = v->next) {
        if (v->render) ghostty_render_state_set(v->render, GHOSTTY_RENDER_STATE_OPT_DIRTY, &dirty);
    }
    return result;
}

int gmux_engine_memory_usage(GmuxEngine *e, GmuxMemoryUsage *out) {
    GhosttyTerminalMemoryUsage usage = GHOSTTY_INIT_SIZED(GhosttyTerminalMemoryUsage);
    int result = ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MEMORY_USAGE, &usage);
    if (result) return result;
    *out = (GmuxMemoryUsage){
        .compression_supported = usage.compression_supported,
        .pages = usage.primary_pages + usage.alternate_pages,
        .virtual_bytes = usage.primary_virtual_bytes + usage.alternate_virtual_bytes,
        .resident_bytes = usage.primary_resident_bytes + usage.alternate_resident_bytes,
        .compressed_pages = usage.primary_compressed_pages + usage.alternate_compressed_pages,
        .compressed_bytes = usage.primary_compressed_bytes + usage.alternate_compressed_bytes,
        .image_bytes = usage.primary_image_bytes + usage.alternate_image_bytes,
        .prompt_anchors = e->prompt_count,
        .prompt_anchor_bytes = e->prompt_capacity * sizeof(*e->prompts),
    };
    return 0;
}

int gmux_engine_compression_activity(GmuxEngine *e, uint64_t *activity) {
    return ghostty_terminal_compression_activity(e->terminal, activity);
}

int gmux_engine_compress(GmuxEngine *e, int *out) {
    GhosttyTerminalCompressionResult result;
    int error = ghostty_terminal_compress(e->terminal,
        GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL, &result);
    if (error) return error;
    switch (result) {
    case GHOSTTY_TERMINAL_COMPRESSION_RESULT_UNSUPPORTED: *out = GMUX_COMPRESSION_UNSUPPORTED; break;
    case GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING: *out = GMUX_COMPRESSION_PENDING; break;
    case GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE: *out = GMUX_COMPRESSION_COMPLETE; break;
    default: return -1;
    }
    return 0;
}

// Serialized terminal state, distinct from gmux_engine_snapshot's viewport.
int gmux_engine_checkpoint(GmuxEngine *e, GmuxWriterFn write, void *userdata,
    bool include_images, bool *has_images) {
    GhosttyWriter writer = {.write = write, .userdata = userdata};
    return ghostty_snapshot_encode_state(e->terminal, writer, include_images, has_images);
}

// Zig retains the allocator descriptor on the terminal and its tracked refs.
// Charge allocations only during the synchronous decode, without lending
// the live terminal any pointer to the current restore's stack.
static _Thread_local size_t *snapshot_usage;
static const size_t snapshot_limit = 64 * 1024 * 1024;

static void *snapshot_alloc(void *ctx, size_t len, uint8_t alignment, uintptr_t ra) {
    (void)ctx; (void)ra;
    if (snapshot_usage && len > snapshot_limit - *snapshot_usage) return NULL;
    if (alignment >= sizeof(size_t) * 8) return NULL;
    size_t align = (size_t)1 << alignment;
    void *ptr = NULL;
    if (align <= _Alignof(max_align_t)) ptr = malloc(len);
    else if (posix_memalign(&ptr, align, len)) return NULL;
    if (ptr && snapshot_usage) *snapshot_usage += len;
    return ptr;
}
static void snapshot_free(void *ctx, void *ptr, size_t len, uint8_t alignment, uintptr_t ra) {
    (void)ctx; (void)alignment; (void)ra;
    if (snapshot_usage) *snapshot_usage -= len;
    free(ptr);
}
static const GhosttyAllocatorVtable snapshot_vtable = {
    .alloc = snapshot_alloc, .free = snapshot_free,
};
static const GhosttyAllocator snapshot_allocator = {.vtable = &snapshot_vtable};

int gmux_engine_restore(const uint8_t *data, size_t len, const GmuxRetentionLimits *limits,
    void *userdata, GmuxEventFn callback, GmuxEngine **out, uint16_t *cols, uint16_t *rows) {
    int result = gmux_kitty_png_init();
    if (result) return result;
    GhosttySnapshotDecoder decoder = NULL;
    GhosttyTerminal terminal = NULL;
    const bool enabled = true;
    const size_t continuation_max = 0;
    size_t used = 0, consumed = 0;
    snapshot_usage = &used;
    result = ghostty_snapshot_decoder_new_buf(&snapshot_allocator, &decoder, data, len);
    if (!result) result = ghostty_snapshot_decoder_set(decoder,
        GHOSTTY_SNAPSHOT_DECODER_OPT_MAX_CONTINUATION_BYTES, &continuation_max);
    if (!result) result = ghostty_snapshot_decoder_set(decoder,
        GHOSTTY_SNAPSHOT_DECODER_OPT_COMPRESS_HISTORY, &enabled);
    if (!result) result = ghostty_snapshot_decoder_set(decoder,
        GHOSTTY_SNAPSHOT_DECODER_OPT_FIT_HYPERLINKS, &enabled);
    if (!result) result = ghostty_snapshot_decoder_ready(decoder, &terminal);
    if (!result) result = ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_COLS, cols);
    if (!result) result = ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_ROWS, rows);
    if (!result && (!*cols || !*rows || *cols > GMUX_MAX_GRID_AXIS || *rows > GMUX_MAX_GRID_AXIS ||
        (size_t)*cols * *rows > GMUX_MAX_GRID_CELLS)) result = GHOSTTY_INVALID_VALUE;
    // Apply the current policy before older pages are prepended, in newest-first order.
    if (!result) result = terminal_retention(terminal, limits);
    if (!result) {
        do {
            result = ghostty_snapshot_decoder_next(decoder);
        } while (result == GHOSTTY_SUCCESS);
        if (result == GHOSTTY_NO_VALUE) result = ghostty_snapshot_decoder_get(decoder,
            GHOSTTY_SNAPSHOT_DECODER_DATA_SOURCE_OFFSET, &consumed);
        if (!result && consumed != len) result = GHOSTTY_INVALID_VALUE;
    }
    uint64_t saved_rows = 0;
    if (!result && ghostty_snapshot_decoder_get(decoder,
        GHOSTTY_SNAPSHOT_DECODER_DATA_HISTORY_ROWS_PRIMARY, &saved_rows)) saved_rows = UINT64_MAX;
    ghostty_snapshot_decoder_free(decoder);
    snapshot_usage = NULL;
    if (result) {
        ghostty_terminal_free(terminal);
        return result;
    }
    *out = engine_new(terminal, userdata, callback);
    if (*out) {
        // Leaving a saved alternate screen can evict a row before tracking starts.
        // Without scrollback the row count cannot show it, so assume that it did.
        bool unseen = gmux_engine_alternate_screen(*out) &&
            !limits->max_bytes.unlimited && !limits->max_bytes.value;
        (*out)->restored_history = unseen ? UINT64_MAX : saved_rows;
        track_restored(*out);
    }
    return *out ? GHOSTTY_SUCCESS : GHOSTTY_OUT_OF_MEMORY;
}

int gmux_engine_prepare_shell(GmuxEngine *e, uint32_t cw, uint32_t ch) {
    int result = ghostty_snapshot_prepare_shell(e->terminal);
    if (result) return result;
    // Primary history can only be tracked once a saved alternate screen is left.
    if (!e->checkpoint_row) track_restored(e);
    e->cell_width = cw;
    e->cell_height = ch;
    return 0;
}

static int formatter_new(const GhosttyAllocator *allocator, GhosttyTerminal terminal,
    GhosttyFormatterFormat emit, bool unwrap, bool trim, GhosttyFormatter *out) {
    *out = NULL;
    GhosttyFormatter formatter;
    if (ghostty_formatter_terminal_new(allocator, &formatter, terminal)) return -1;
    GhosttyFormatterExtras extras = 0;
    if (ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_EMIT, &emit) ||
        ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_UNWRAP, &unwrap) ||
        ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_TRIM, &trim) ||
        ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_EXTRAS, &extras)) {
        ghostty_formatter_free(formatter);
        return -1;
    }
    *out = formatter;
    return 0;
}
static int format_terminal_range(GhosttyFormatter formatter,
    const GhosttySelection *selection, GhosttyWriter writer) {
    if (ghostty_formatter_set(formatter, GHOSTTY_FORMATTER_OPT_SELECTION, selection)) return -1;
    return ghostty_formatter_format(formatter, writer) == GHOSTTY_SUCCESS ? 0 : -1;
}

int gmux_engine_theme(GmuxEngine *e, const uint8_t *background,
    const uint8_t *foreground, const uint8_t *cursor, const uint8_t *ansi, bool dark) {
    Appearance appearance=e->appearance;
    memcpy(appearance.background, background, 3);
    memcpy(appearance.foreground, foreground, 3);
    memcpy(appearance.cursor, cursor, 3);
    memcpy(appearance.ansi, ansi, sizeof(appearance.ansi));
    appearance.dark=dark;
    bool changed = e->applied.cursor_style != UINT8_MAX && e->dark != dark;
    int result=apply_appearance(e, &appearance);
    if (result) return result;
    e->appearance=appearance;
    e->dark = dark;
    GhosttyTerminalModeConfig mode = {.mode = ghostty_mode_new(2031, false)};
    if (changed && !ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MODE, &mode) && mode.value) {
        uint8_t report[32];
        size_t len = 0;
        if (!ghostty_color_scheme_report_encode(dark ? GHOSTTY_COLOR_SCHEME_DARK : GHOSTTY_COLOR_SCHEME_LIGHT,
            report, sizeof(report), &len))
            e->callback(e->userdata, 0, (const uint8_t *)report, len);
    }
    return 0;
}
void gmux_engine_view_theme(GmuxView *v, const uint8_t *background,
    const uint8_t *foreground, const uint8_t *cursor, const uint8_t *ansi, bool dark) {
    memcpy(v->appearance.background, background, 3);
    memcpy(v->appearance.foreground, foreground, 3);
    memcpy(v->appearance.cursor, cursor, 3);
    memcpy(v->appearance.ansi, ansi, sizeof(v->appearance.ansi));
    v->appearance.dark=dark;
}
int gmux_engine_view_cursor_blink(GmuxView *v, bool blink) {
    v->appearance.cursor_blink = blink;
    return 0;
}
int gmux_engine_cursor_blink(GmuxEngine *e, bool blink) {
    Appearance appearance = e->appearance;
    appearance.cursor_blink = blink;
    int result = apply_appearance(e, &appearance);
    if (!result) e->appearance = appearance;
    return result;
}
int gmux_engine_view_cursor_style(GmuxView *v, uint8_t style) {
    if (style > GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW) return GHOSTTY_INVALID_VALUE;
    v->appearance.cursor_style=style;
    return 0;
}
int gmux_engine_use_view_appearance(GmuxEngine *e, GmuxView *v) {
    if (v->owner != e || e->view_history) return GHOSTTY_INVALID_VALUE;
    int result=gmux_engine_theme(e, v->appearance.background, v->appearance.foreground,
        v->appearance.cursor, (const uint8_t *)v->appearance.ansi, v->appearance.dark);
    if (result) return result;
    if ((result = gmux_engine_cursor_style(e, v->appearance.cursor_style))) return result;
    return gmux_engine_cursor_blink(e, v->appearance.cursor_blink);
}
bool gmux_engine_feed(GmuxEngine *e, const uint8_t *data, size_t len, size_t *consumed) {
    *consumed = 0;
    if (e->read_id || e->kitty_media) return false;
    e->feeding = true;
    e->graphics_staged = 0;
    bool changed = false;
    unsigned stops = 0;
    size_t erase = tracks_erase(e) ? next_erase(e, data, 0, len) : len + 1;
    while (*consumed < len && !e->read_id && stops++ < 64) {
        const uint8_t *part = data + *consumed;
        // Stop after an erase to see which screen it applied to.
        size_t left = (erase < len ? erase : len) - *consumed;
        // OSC_END stops on ESC, before the ST backslash. Completing that
        // terminator cannot mutate cells, and must not dirty status-only feeds.
        if (e->feed_st && part[0] == 0x5c) {
            ghostty_terminal_vt_write(e->terminal, part, 1);
            (*consumed)++;
            e->feed_st = false;
            e->feed_escape = false;
            continue;
        }
        bool prior_escape = e->feed_escape || e->feed_st;
        e->feed_st = false;
        e->feed_escape = false;
        bool was_ground = false;
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_VT_GROUND, &was_ground);
        if (e->clear_pending && was_ground) changed |= gmux_engine_clear_screen(e) == 0;
        GhosttyTerminalWriteStop stop = GHOSTTY_INIT_SIZED(GhosttyTerminalWriteStop);
        uint32_t boundaries = GHOSTTY_TERMINAL_BOUNDARY_OSC_START |
            GHOSTTY_TERMINAL_BOUNDARY_OSC_END | GHOSTTY_TERMINAL_BOUNDARY_APC_END;
        if (e->clear_pending && !was_ground) boundaries |= GHOSTTY_TERMINAL_BOUNDARY_GROUND;
        int rc = ghostty_terminal_vt_write_until(e->terminal, part, left, boundaries, &stop);
        if (rc != GHOSTTY_SUCCESS && rc != GHOSTTY_NO_VALUE) break;
        if (stop.reached & GHOSTTY_TERMINAL_BOUNDARY_OSC_START) {
            size_t intro = stop.introducer == GHOSTTY_TERMINAL_STRING_INTRODUCER_C1 ? 1 : (prior_escape ? 1 : 2);
            changed |= stop.consumed > intro || (!was_ground && !prior_escape && !e->feed_osc);
            e->feed_osc = true;
            e->status_reported = false;
        } else if (stop.reached & GHOSTTY_TERMINAL_BOUNDARY_OSC_END) {
            changed |= !e->feed_osc || !e->status_reported;
            e->feed_osc = false;
            e->feed_st = stop.end == GHOSTTY_TERMINAL_STRING_END_ST_ESC;
        } else if (!e->feed_osc) {
            bool bare_escape = was_ground && stop.consumed == 1 && part[0] == 0x1b;
            e->feed_escape = bare_escape;
            changed |= !bare_escape;
        }
        *consumed += stop.consumed;
        if (*consumed == erase) {
            // The alternate screen has no history. A reset always leaves it.
            if (!gmux_engine_alternate_screen(e)) e->history_erased = true;
            erase = tracks_erase(e) ? next_erase(e, data, erase, len) : len + 1;
        }
        if (e->defer_kitty_media && (stop.reached & GHOSTTY_TERMINAL_BOUNDARY_APC_END)) {
            e->kitty_media = ghostty_terminal_gmux_kitty_media_take(e->terminal);
            if (e->kitty_media) break;
        }
        // Kitty APCs can replace pixels needed by the next synchronized frame.
        if (!stop.consumed || e->graphics_staged >= 1024 * 1024) break;
    }
    if (e->clear_pending && !e->read_id && !e->kitty_media) {
        bool ground = false;
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_VT_GROUND, &ground);
        if (ground) changed |= gmux_engine_clear_screen(e) == 0;
    }
    if (tracks_erase(e)) track_tail(e, data, *consumed);
    if (changed) {
        e->text_generation++;
        if (e->prompt_count || e->output.point || e->completed_output.point) shell_prune(e);
    }
    e->feeding = false;
    return changed;
}

extern void ghostty_terminal_gmux_erase_above(GhosttyTerminal, uint32_t);

int gmux_engine_clear_screen(GmuxEngine *e) {
    e->clear_pending = false;
    GhosttyTerminalScreen screen;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen)
        || screen != GHOSTTY_TERMINAL_SCREEN_PRIMARY) return -1;
    bool ground = false;
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_VT_GROUND, &ground);
    if (!ground) {
        // Never splice host commands into a partial OSC, CSI, or UTF-8 character.
        e->clear_pending = true;
        return 0;
    }
    e->feed_osc = e->feed_escape = e->feed_st = false;
    GhosttyTerminalModeConfig hold = {.mode = GHOSTTY_MODE_SYNCHRONIZED_OUTPUT, .value = false};
    ghostty_terminal_set(e->terminal, GHOSTTY_TERMINAL_OPT_MODE, &hold);
    end_render_hold(e);
    // A program still holds input it has not read, so keep showing it.
    bool prompt = false;
    uint32_t row = shell_input_row(e, &prompt);
    e->text_generation++;
    e->history_reset++;
    e->history_erased = e->has_checkpoint;
    shell_clear_above(e, prompt);
    ghostty_terminal_gmux_erase_above(e->terminal, row);
    gmux_engine_clear_selection(e);
    shell_output_clear(&e->output_anchor);
    for (GmuxView *v = e->views; v; v = v->next) {
        ghostty_tracked_grid_ref_free(v->viewport); v->viewport = NULL;
        ghostty_tracked_grid_ref_free(v->selection_start); v->selection_start = NULL;
        ghostty_tracked_grid_ref_free(v->selection_end); v->selection_end = NULL;
        ghostty_tracked_grid_ref_free(v->selection_anchor); v->selection_anchor = NULL;
        shell_output_clear(&v->output_anchor);
        v->selection_cache.valid = 0;
    }
    gmux_engine_scroll(e, 0, true);
    return 0;
}
int gmux_engine_cursor_style(GmuxEngine *e, uint8_t style) {
    if (style > GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW) return GHOSTTY_INVALID_VALUE;
    Appearance appearance=e->appearance;
    appearance.cursor_style=style;
    int result=apply_appearance(e, &appearance);
    if (!result) e->appearance=appearance;
    return result;
}
extern GhosttyResult ghostty_terminal_gmux_resize_with_cell_subpixels(GhosttyTerminal,
    uint16_t, uint16_t, uint32_t, uint32_t, uint32_t, uint32_t);

int gmux_engine_resize(GmuxEngine *e, uint16_t cols, uint16_t rows, uint32_t cw, uint32_t ch,
        uint32_t subpixel_width, uint32_t subpixel_height) {
    uint16_t previous_cols = 0, previous_rows = 0;
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &previous_cols);
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ROWS, &previous_rows);
    int result = ghostty_terminal_gmux_resize_with_cell_subpixels(
        e->terminal, cols, rows, cw, ch, subpixel_width, subpixel_height);
    if (result) return result;
    if (cols != previous_cols || rows != previous_rows) {
        e->text_generation++;
        e->history_reset++;
        shell_prune(e);
    }
    // Libghostty sends the resize report itself, using these same metrics.
    e->cell_width = cw;
    e->cell_height = ch;
    e->cell_subpixels[0] = subpixel_width;
    e->cell_subpixels[1] = subpixel_height;
    return 0;
}
void gmux_engine_scroll(GmuxEngine *e, intptr_t delta, bool bottom) {
    // View enter/leave restores the live viewport around every client frame.
    // A redundant scroll still changes Ghostty's compression activity token.
    bool active = false;
    if (bottom && !ghostty_terminal_get(e->terminal,
        GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE, &active) && active) return;
    GhosttyTerminalScrollViewport scroll = {
        .tag = bottom ? GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM : GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
        .value = {.delta = delta}
    };
    ghostty_terminal_scroll_viewport(e->terminal, scroll);
}
void gmux_engine_scroll_to(GmuxEngine *e, uint64_t row) {
    GhosttyTerminalScrollViewport scroll = {
        .tag = GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW,
        .value = {.row = row > SIZE_MAX ? SIZE_MAX : (size_t)row}
    };
    ghostty_terminal_scroll_viewport(e->terminal, scroll);
}
size_t gmux_engine_string(GmuxEngine *e, int pwd, uint8_t *out, size_t cap) {
    GhosttyString s = {0};
    ghostty_terminal_get(e->terminal, pwd ? GHOSTTY_TERMINAL_DATA_PWD : GHOSTTY_TERMINAL_DATA_TITLE, &s);
    size_t len = s.len < cap ? s.len : cap;
    if (len) memcpy(out, s.ptr, len);
    return len;
}
int gmux_engine_alternate_screen(GmuxEngine *e) {
    GhosttyTerminalScreen screen;
    return !ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen)
        && screen == GHOSTTY_TERMINAL_SCREEN_ALTERNATE;
}
int gmux_engine_mode(GmuxEngine *e, int mode) {
    if (!mode) {
        bool value = false;
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING, &value);
        return value;
    }
    GhosttyTerminalModeConfig m = {.mode = ghostty_mode_new((uint16_t)mode, false)};
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MODE, &m)) return 0;
    return m.value;
}
static bool read_paste(void *ud, GhosttyString mime, GhosttyWriter writer) {
    (void)mime;
    const GhosttyString *text = ud;
    return !text->len || writer.write(writer.userdata, (const uint8_t *)text->ptr, text->len);
}
int gmux_engine_paste(GmuxEngine *engine, const uint8_t *data, size_t len, bool allow_unsafe, bool *rejected) {
    GhosttyString text = {.ptr = data, .len = len};
    GhosttyString mime = {.ptr = (const uint8_t *)"text/plain", .len = 10};
    GhosttyPaste paste = GHOSTTY_INIT_SIZED(GhosttyPaste);
    paste.location = GHOSTTY_CLIPBOARD_LOCATION_STANDARD;
    // Scripted/text pastes never create clipboard permission grants.
    paste.source = GHOSTTY_PASTE_SOURCE_TEXT;
    paste.mimes = &mime;
    paste.mimes_len = 1;
    paste.reader = (GhosttyMimeReader){.read = read_paste, .userdata = &text};
    paste.allow_unsafe = allow_unsafe;
    GhosttyResult result = ghostty_terminal_paste(engine->terminal, &paste, NULL);
    *rejected = result == GHOSTTY_REJECTED;
    return result;
}
static bool no_paste_data(void *ud, GhosttyString mime, GhosttyWriter writer) {
    (void)ud; (void)mime; (void)writer; return false;
}
int gmux_engine_user_paste(GmuxEngine *e, uint8_t destination, const GmuxText *mimes, size_t count) {
    if (count > 16 || destination > GMUX_CLIPBOARD_PRIMARY || !gmux_engine_mode(e, 5522)) return -1;
    GhosttyString names[16];
    for (size_t i = 0; i < count; i++) names[i] = (GhosttyString){mimes[i].ptr, mimes[i].len};
    GhosttyPaste paste = GHOSTTY_INIT_SIZED(GhosttyPaste);
    paste.source = GHOSTTY_PASTE_SOURCE_CLIPBOARD;
    paste.location = destination == GMUX_CLIPBOARD_PRIMARY ? GHOSTTY_CLIPBOARD_LOCATION_PRIMARY : GHOSTTY_CLIPBOARD_LOCATION_STANDARD;
    paste.mimes = names; paste.mimes_len = count;
    paste.reader = (GhosttyMimeReader){.read = no_paste_data};
    return ghostty_terminal_paste(e->terminal, &paste, NULL);
}
static int update_history_cache(GmuxEngine *e, const GmuxFrame *frame,
    const GhosttyRenderStateColors *colors) {
    HistoryCache *history = e->view_history ? e->view_history : &e->history;
    GhosttyTerminalScreen screen;
    GhosttyTerminalModeConfig reverse = {.mode = GHOSTTY_MODE_REVERSE_COLORS};
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MODE, &reverse)) return -1;
    bool reset = !history->state.generation || history->reset != e->history_reset ||
        history->cols != frame->cols || history->rows != frame->rows || history->screen != screen ||
        history->reverse != reverse.value ||
        memcmp(&history->foreground, &colors->foreground, sizeof(history->foreground)) ||
        memcmp(&history->background, &colors->background, sizeof(history->background)) ||
        memcmp(history->palette, colors->palette, sizeof(history->palette));
    if (!reset && history->text_generation == e->text_generation) return 0;
    if (!reset && history->history_rows) {
        // Two adjacent history rows distinguish pruning from references that
        // collapse to the same fallback position after history is erased.
        GhosttyPointCoordinate point, previous;
        if (!history->anchor || ghostty_tracked_grid_ref_point(history->anchor,
                GHOSTTY_POINT_TAG_SCREEN, &point) || point.y >= history->history_rows ||
            point.y >= frame->scrollback.total - frame->rows ||
            (history->history_rows > 1 && (!history->previous ||
                ghostty_tracked_grid_ref_point(history->previous, GHOSTTY_POINT_TAG_SCREEN, &previous) ||
                previous.y + 1 != point.y))) {
            reset = true;
        } else {
            history->state.origin += history->history_rows - 1 - point.y;
        }
    }
    if (reset) history->state.grid_generation++;
    // With only one anchor, invalidate cached text on writes even if the grid is stable.
    if (reset || history->history_rows == 1) {
        if (++history->state.generation == 0) history->state.generation = 1;
        history->state.origin = 0;
    }
    history->history_rows = frame->scrollback.total - frame->rows;
    if (history->history_rows) {
        if (history->history_rows > UINT32_MAX) return -1;
        GhosttyPoint point = {.tag=GHOSTTY_POINT_TAG_SCREEN,
            .value.coordinate={0, (uint32_t)(history->history_rows - 1)}};
        if (history->anchor) {
            if (ghostty_tracked_grid_ref_set(history->anchor, e->terminal, point)) return -1;
        } else if (ghostty_terminal_grid_ref_track(e->terminal, point, &history->anchor)) return -1;
    } else {
        ghostty_tracked_grid_ref_free(history->anchor); history->anchor = NULL;
    }
    if (history->history_rows > 1) {
        GhosttyPoint point = {.tag=GHOSTTY_POINT_TAG_SCREEN,
            .value.coordinate={0, (uint32_t)(history->history_rows - 2)}};
        if (history->previous) {
            if (ghostty_tracked_grid_ref_set(history->previous, e->terminal, point)) return -1;
        } else if (ghostty_terminal_grid_ref_track(e->terminal, point, &history->previous)) return -1;
    } else {
        ghostty_tracked_grid_ref_free(history->previous); history->previous = NULL;
    }
    history->cols = frame->cols; history->rows = frame->rows;
    history->screen = screen; history->reverse = reverse.value;
    history->reset = e->history_reset;
    history->text_generation = e->text_generation;
    history->foreground = colors->foreground; history->background = colors->background;
    memcpy(history->palette, colors->palette, sizeof(history->palette));
    return 0;
}
GmuxHistory gmux_engine_history_state(GmuxEngine *e) {
    return (e->view_history ? e->view_history : &e->history)->state;
}
int gmux_engine_snapshot(GmuxEngine *e, GmuxFrame *frame, bool pty_password_input, GmuxCellFn write, void *userdata, size_t cap, uint8_t *row_flags) {
    if (e->appearance_error) return -1;
    if (!e->view_held) gmux_engine_expire_render_hold(e);
    if (e->held) {
        GhosttyRenderStateDirty dirty=GHOSTTY_RENDER_STATE_DIRTY_FULL;
        ghostty_render_state_set(e->render, GHOSTTY_RENDER_STATE_OPT_DIRTY, &dirty);
    }
    if (!e->held && ghostty_render_state_update(e->render, e->terminal)) return -1;
    if (!e->held && ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &e->scrollbar)) return -1;
    frame->scrollback = (GmuxScrollback){e->scrollbar.total, e->scrollbar.offset, e->scrollbar.len};
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_COLS, &frame->cols);
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_ROWS, &frame->rows);
    if ((size_t)frame->cols * frame->rows > cap) return -1;
    GhosttyRenderStateColors colors = GHOSTTY_INIT_SIZED(GhosttyRenderStateColors);
    GhosttyRenderStateCursor cursor = GHOSTTY_INIT_SIZED(GhosttyRenderStateCursor);
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_COLORS, &colors);
    if (!e->held && update_history_cache(e, frame, &colors)) return -1;
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_CURSOR, &cursor);
    memcpy(frame->background, &colors.background, 3);
    memcpy(frame->foreground, &colors.foreground, 3);
    memcpy(frame->cursor, colors.cursor_has_value ? &colors.cursor : &colors.foreground, 3);
    frame->cursor_x = cursor.viewport_x;
    frame->cursor_y = cursor.viewport_y;
    frame->cursor_password_input = cursor.password_input || pty_password_input;
    frame->cursor_visible = cursor.viewport_has_value && (cursor.visible || frame->cursor_password_input);
    frame->cursor_style = cursor.visual_style;
    frame->cursor_blink = cursor.blinking;
    GhosttyMouseShape shape = GHOSTTY_MOUSE_SHAPE_TEXT;
    // Pointer requests affect the OS cursor immediately, independently of a
    // synchronized-output hold on cells and render-cursor state.
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MOUSE_SHAPE, &shape);
    frame->mouse_shape = mouse_shape_code(shape);
    GhosttyRenderStateDirty dirty = GHOSTTY_RENDER_STATE_DIRTY_FALSE;
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_DIRTY, &dirty);
    ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &e->iterator);
    uint16_t y;
    // Rust keeps the cell buffer between snapshots. Only changed rows need
    // extraction; resize, scrolling and palette changes invalidate the full grid.
    while (ghostty_render_state_row_iterator_next_dirty(e->iterator, &y)) {
        GhosttyRow row;
        bool wrapped = false;
        if (ghostty_render_state_row_get(e->iterator, GHOSTTY_RENDER_STATE_ROW_DATA_RAW, &row) ||
            ghostty_row_get(row, GHOSTTY_ROW_DATA_WRAP, &wrapped)) return -1;
        row_flags[y] = wrapped;
        ghostty_render_state_row_get(e->iterator, GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &e->cells);
        size_t x = 0;
        while (ghostty_render_state_row_cells_next(e->cells)) {
            if (x >= frame->cols || y >= frame->rows) return -1;
            uint8_t text[GMUX_GRAPHEME_MAX_BYTES];
            GmuxCell value = {.text = text};
            GmuxCell *cell = &value;
            GhosttyColorRgb fg = colors.foreground, bg = colors.background;
            ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR, &fg);
            bool explicit_bg = ghostty_render_state_row_cells_get(
                e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR, &bg) == GHOSTTY_SUCCESS;
            GhosttyStyle style = {0};
            ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &style);
            if (style.flags & GHOSTTY_STYLE_FLAG_INVERSE) { GhosttyColorRgb swap = fg; fg = bg; bg = swap; }
            memcpy(cell->fg, &fg, 3); memcpy(cell->bg, &bg, 3);
            cell_style(cell, &style, &colors, explicit_bg);
            GhosttyCell raw;
            GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
            ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &raw);
            ghostty_cell_get(raw, GHOSTTY_CELL_DATA_WIDE, &wide);
            if (wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) cell->flags |= 64;
            if (wide == GHOSTTY_CELL_WIDE_SPACER_HEAD) cell->flags |= 128;
            GhosttyBuffer buffer = {.ptr = text, .cap = sizeof(text)};
            if (ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8, &buffer)) return -1;
            cell->text_len = buffer.len;
            if (!write(userdata, y * frame->cols + x++, cell)) return -1;
        }
    }
    if (!e->held && (dirty != GHOSTTY_RENDER_STATE_DIRTY_FALSE || !e->links.valid))
        links_capture(e->terminal, e->render, e->iterator, &e->links, &e->link_scratch,
            ++e->link_revision, dirty == GHOSTTY_RENDER_STATE_DIRTY_PARTIAL);
    // A held view extracts into scratch cells. Changes captured with the hold
    // still have to reach the live cells once it ends.
    if (!e->held) ghostty_render_state_clean(e->render);
    return dirty != GHOSTTY_RENDER_STATE_DIRTY_FALSE;
}
// Linux evdev identities are stable protocol data; Ghostty enums stay in C.
static GhosttyKey physical_key(uint16_t code) {
    static const GhosttyKey keys[] = {
        [KEY_A] = GHOSTTY_KEY_A,
        [KEY_B] = GHOSTTY_KEY_B,
        [KEY_C] = GHOSTTY_KEY_C,
        [KEY_D] = GHOSTTY_KEY_D,
        [KEY_E] = GHOSTTY_KEY_E,
        [KEY_F] = GHOSTTY_KEY_F,
        [KEY_G] = GHOSTTY_KEY_G,
        [KEY_H] = GHOSTTY_KEY_H,
        [KEY_I] = GHOSTTY_KEY_I,
        [KEY_J] = GHOSTTY_KEY_J,
        [KEY_K] = GHOSTTY_KEY_K,
        [KEY_L] = GHOSTTY_KEY_L,
        [KEY_M] = GHOSTTY_KEY_M,
        [KEY_N] = GHOSTTY_KEY_N,
        [KEY_O] = GHOSTTY_KEY_O,
        [KEY_P] = GHOSTTY_KEY_P,
        [KEY_Q] = GHOSTTY_KEY_Q,
        [KEY_R] = GHOSTTY_KEY_R,
        [KEY_S] = GHOSTTY_KEY_S,
        [KEY_T] = GHOSTTY_KEY_T,
        [KEY_U] = GHOSTTY_KEY_U,
        [KEY_V] = GHOSTTY_KEY_V,
        [KEY_W] = GHOSTTY_KEY_W,
        [KEY_X] = GHOSTTY_KEY_X,
        [KEY_Y] = GHOSTTY_KEY_Y,
        [KEY_Z] = GHOSTTY_KEY_Z,
        [KEY_0] = GHOSTTY_KEY_DIGIT_0,
        [KEY_1] = GHOSTTY_KEY_DIGIT_1,
        [KEY_2] = GHOSTTY_KEY_DIGIT_2,
        [KEY_3] = GHOSTTY_KEY_DIGIT_3,
        [KEY_4] = GHOSTTY_KEY_DIGIT_4,
        [KEY_5] = GHOSTTY_KEY_DIGIT_5,
        [KEY_6] = GHOSTTY_KEY_DIGIT_6,
        [KEY_7] = GHOSTTY_KEY_DIGIT_7,
        [KEY_8] = GHOSTTY_KEY_DIGIT_8,
        [KEY_9] = GHOSTTY_KEY_DIGIT_9,
        [KEY_GRAVE] = GHOSTTY_KEY_BACKQUOTE,
        [KEY_BACKSLASH] = GHOSTTY_KEY_BACKSLASH,
        [KEY_LEFTBRACE] = GHOSTTY_KEY_BRACKET_LEFT,
        [KEY_RIGHTBRACE] = GHOSTTY_KEY_BRACKET_RIGHT,
        [KEY_COMMA] = GHOSTTY_KEY_COMMA,
        [KEY_EQUAL] = GHOSTTY_KEY_EQUAL,
        [KEY_MINUS] = GHOSTTY_KEY_MINUS,
        [KEY_DOT] = GHOSTTY_KEY_PERIOD,
        [KEY_APOSTROPHE] = GHOSTTY_KEY_QUOTE,
        [KEY_SEMICOLON] = GHOSTTY_KEY_SEMICOLON,
        [KEY_SLASH] = GHOSTTY_KEY_SLASH,
        [KEY_102ND] = GHOSTTY_KEY_INTL_BACKSLASH,
        [KEY_RO] = GHOSTTY_KEY_INTL_RO,
        [KEY_YEN] = GHOSTTY_KEY_INTL_YEN,
        [KEY_HENKAN] = GHOSTTY_KEY_CONVERT,
        [KEY_MUHENKAN] = GHOSTTY_KEY_NON_CONVERT,
        [KEY_KATAKANAHIRAGANA] = GHOSTTY_KEY_KANA_MODE,
        [KEY_SPACE] = GHOSTTY_KEY_SPACE,
        [KEY_ENTER] = GHOSTTY_KEY_ENTER,
        [KEY_TAB] = GHOSTTY_KEY_TAB,
        [KEY_ESC] = GHOSTTY_KEY_ESCAPE,
        [KEY_BACKSPACE] = GHOSTTY_KEY_BACKSPACE,
        [KEY_LEFTSHIFT] = GHOSTTY_KEY_SHIFT_LEFT,
        [KEY_RIGHTSHIFT] = GHOSTTY_KEY_SHIFT_RIGHT,
        [KEY_LEFTCTRL] = GHOSTTY_KEY_CONTROL_LEFT,
        [KEY_RIGHTCTRL] = GHOSTTY_KEY_CONTROL_RIGHT,
        [KEY_LEFTALT] = GHOSTTY_KEY_ALT_LEFT,
        [KEY_RIGHTALT] = GHOSTTY_KEY_ALT_RIGHT,
        [KEY_LEFTMETA] = GHOSTTY_KEY_META_LEFT,
        [KEY_RIGHTMETA] = GHOSTTY_KEY_META_RIGHT,
        [KEY_CAPSLOCK] = GHOSTTY_KEY_CAPS_LOCK,
        [KEY_NUMLOCK] = GHOSTTY_KEY_NUM_LOCK,
        [KEY_SCROLLLOCK] = GHOSTTY_KEY_SCROLL_LOCK,
        [KEY_SYSRQ] = GHOSTTY_KEY_PRINT_SCREEN,
        [KEY_PAUSE] = GHOSTTY_KEY_PAUSE,
        [KEY_COMPOSE] = GHOSTTY_KEY_CONTEXT_MENU,
        [KEY_UP] = GHOSTTY_KEY_ARROW_UP,
        [KEY_DOWN] = GHOSTTY_KEY_ARROW_DOWN,
        [KEY_LEFT] = GHOSTTY_KEY_ARROW_LEFT,
        [KEY_RIGHT] = GHOSTTY_KEY_ARROW_RIGHT,
        [KEY_HOME] = GHOSTTY_KEY_HOME,
        [KEY_END] = GHOSTTY_KEY_END,
        [KEY_INSERT] = GHOSTTY_KEY_INSERT,
        [KEY_DELETE] = GHOSTTY_KEY_DELETE,
        [KEY_PAGEUP] = GHOSTTY_KEY_PAGE_UP,
        [KEY_PAGEDOWN] = GHOSTTY_KEY_PAGE_DOWN,
        [KEY_F1] = GHOSTTY_KEY_F1,
        [KEY_F2] = GHOSTTY_KEY_F2,
        [KEY_F3] = GHOSTTY_KEY_F3,
        [KEY_F4] = GHOSTTY_KEY_F4,
        [KEY_F5] = GHOSTTY_KEY_F5,
        [KEY_F6] = GHOSTTY_KEY_F6,
        [KEY_F7] = GHOSTTY_KEY_F7,
        [KEY_F8] = GHOSTTY_KEY_F8,
        [KEY_F9] = GHOSTTY_KEY_F9,
        [KEY_F10] = GHOSTTY_KEY_F10,
        [KEY_F11] = GHOSTTY_KEY_F11,
        [KEY_F12] = GHOSTTY_KEY_F12,
        [KEY_F13] = GHOSTTY_KEY_F13,
        [KEY_F14] = GHOSTTY_KEY_F14,
        [KEY_F15] = GHOSTTY_KEY_F15,
        [KEY_F16] = GHOSTTY_KEY_F16,
        [KEY_F17] = GHOSTTY_KEY_F17,
        [KEY_F18] = GHOSTTY_KEY_F18,
        [KEY_F19] = GHOSTTY_KEY_F19,
        [KEY_F20] = GHOSTTY_KEY_F20,
        [KEY_F21] = GHOSTTY_KEY_F21,
        [KEY_F22] = GHOSTTY_KEY_F22,
        [KEY_F23] = GHOSTTY_KEY_F23,
        [KEY_F24] = GHOSTTY_KEY_F24,
        [KEY_KP0] = GHOSTTY_KEY_NUMPAD_0,
        [KEY_KP1] = GHOSTTY_KEY_NUMPAD_1,
        [KEY_KP2] = GHOSTTY_KEY_NUMPAD_2,
        [KEY_KP3] = GHOSTTY_KEY_NUMPAD_3,
        [KEY_KP4] = GHOSTTY_KEY_NUMPAD_4,
        [KEY_KP5] = GHOSTTY_KEY_NUMPAD_5,
        [KEY_KP6] = GHOSTTY_KEY_NUMPAD_6,
        [KEY_KP7] = GHOSTTY_KEY_NUMPAD_7,
        [KEY_KP8] = GHOSTTY_KEY_NUMPAD_8,
        [KEY_KP9] = GHOSTTY_KEY_NUMPAD_9,
        [KEY_KPPLUS] = GHOSTTY_KEY_NUMPAD_ADD,
        [KEY_KPMINUS] = GHOSTTY_KEY_NUMPAD_SUBTRACT,
        [KEY_KPASTERISK] = GHOSTTY_KEY_NUMPAD_MULTIPLY,
        [KEY_KPSLASH] = GHOSTTY_KEY_NUMPAD_DIVIDE,
        [KEY_KPDOT] = GHOSTTY_KEY_NUMPAD_DECIMAL,
        [KEY_KPCOMMA] = GHOSTTY_KEY_NUMPAD_COMMA,
        [KEY_KPEQUAL] = GHOSTTY_KEY_NUMPAD_EQUAL,
        [KEY_KPENTER] = GHOSTTY_KEY_NUMPAD_ENTER,
    };
    return code < sizeof(keys) / sizeof(keys[0]) ? keys[code] : GHOSTTY_KEY_UNIDENTIFIED;
}

static GhosttyKey key_for(uint16_t physical, const char *name) {
    GhosttyKey native = physical_key(physical);
    // Navigation keysyms on the numeric pad select Ghostty's keypad variants.
    // Other known native keys need no string comparisons.
    if (native != GHOSTTY_KEY_UNIDENTIFIED &&
        !(physical >= KEY_KP7 && physical <= KEY_KPDOT) &&
        physical != KEY_KPCOMMA) return native;
    // Keypad keys must stay distinct even when they produce the same Unicode
    // character as a writing-system key. Application keypad mode relies on it.
    #define KEY(n, k) if (!strcmp(name, n)) return GHOSTTY_KEY_##k
    KEY("KP_0", NUMPAD_0); KEY("KP_1", NUMPAD_1); KEY("KP_2", NUMPAD_2);
    KEY("KP_3", NUMPAD_3); KEY("KP_4", NUMPAD_4); KEY("KP_5", NUMPAD_5);
    KEY("KP_6", NUMPAD_6); KEY("KP_7", NUMPAD_7); KEY("KP_8", NUMPAD_8);
    KEY("KP_9", NUMPAD_9); KEY("KP_Add", NUMPAD_ADD); KEY("KP_Subtract", NUMPAD_SUBTRACT);
    KEY("KP_Multiply", NUMPAD_MULTIPLY); KEY("KP_Divide", NUMPAD_DIVIDE);
    KEY("KP_Decimal", NUMPAD_DECIMAL); KEY("KP_Separator", NUMPAD_SEPARATOR);
    KEY("KP_Equal", NUMPAD_EQUAL); KEY("KP_Enter", NUMPAD_ENTER);
    KEY("KP_Up", NUMPAD_UP); KEY("KP_Down", NUMPAD_DOWN);
    KEY("KP_Left", NUMPAD_LEFT); KEY("KP_Right", NUMPAD_RIGHT);
    KEY("KP_Home", NUMPAD_HOME); KEY("KP_End", NUMPAD_END);
    KEY("KP_Page_Up", NUMPAD_PAGE_UP); KEY("KP_Page_Down", NUMPAD_PAGE_DOWN);
    KEY("KP_Insert", NUMPAD_INSERT); KEY("KP_Delete", NUMPAD_DELETE);
    KEY("KP_Begin", NUMPAD_BEGIN);
    // Extended keyboard mode can report these keys even though they produce
    // no Unicode text. Keep left and right modifiers distinct.
    KEY("Shift_L", SHIFT_LEFT); KEY("Shift_R", SHIFT_RIGHT);
    KEY("Control_L", CONTROL_LEFT); KEY("Control_R", CONTROL_RIGHT);
    KEY("Alt_L", ALT_LEFT); KEY("Alt_R", ALT_RIGHT);
    KEY("Super_L", META_LEFT); KEY("Super_R", META_RIGHT);
    KEY("Meta_L", META_LEFT); KEY("Meta_R", META_RIGHT);
    KEY("Caps_Lock", CAPS_LOCK); KEY("Num_Lock", NUM_LOCK);
    KEY("Scroll_Lock", SCROLL_LOCK); KEY("Print", PRINT_SCREEN); KEY("Pause", PAUSE);
    KEY("Menu", CONTEXT_MENU);
    if (native != GHOSTTY_KEY_UNIDENTIFIED) return native;
    // No native identity is available for text-only callers or unknown codes.
    // Never infer a physical writing-system key from the resulting character.
    KEY("Henkan_Mode", CONVERT); KEY("Henkan", CONVERT); KEY("Muhenkan", NON_CONVERT);
    KEY("Hiragana_Katakana", KANA_MODE);
    KEY("Return", ENTER); KEY("BackSpace", BACKSPACE);
    KEY("Tab", TAB); KEY("ISO_Left_Tab", TAB); KEY("Escape", ESCAPE);
    KEY("Up", ARROW_UP); KEY("Down", ARROW_DOWN); KEY("Left", ARROW_LEFT); KEY("Right", ARROW_RIGHT);
    KEY("Home", HOME); KEY("End", END); KEY("Insert", INSERT); KEY("Delete", DELETE);
    KEY("Page_Up", PAGE_UP); KEY("Page_Down", PAGE_DOWN);
    if (name[0] == 'F') { int n = atoi(name + 1); if (n >= 1 && n <= 25) return GHOSTTY_KEY_F1 + n - 1; }
    // GDK's canonical names omit the XKB "XF86" prefix. AudioPlay is the
    // play/pause toggle; the separate AudioPause has no Ghostty identifier.
    KEY("AudioPlay", MEDIA_PLAY_PAUSE); KEY("AudioStop", MEDIA_STOP);
    KEY("AudioNext", MEDIA_TRACK_NEXT); KEY("AudioPrev", MEDIA_TRACK_PREVIOUS);
    KEY("AudioLowerVolume", AUDIO_VOLUME_DOWN); KEY("AudioRaiseVolume", AUDIO_VOLUME_UP);
    KEY("AudioMute", AUDIO_VOLUME_MUTE);
    // Recognize browser keys, but leave encoding to Ghostty. Kitty defines
    // no browser functional codes, so these currently emit no terminal bytes.
    KEY("Back", BROWSER_BACK); KEY("Forward", BROWSER_FORWARD);
    KEY("Refresh", BROWSER_REFRESH); KEY("Reload", BROWSER_REFRESH);
    KEY("Stop", BROWSER_STOP); KEY("Search", BROWSER_SEARCH);
    KEY("Favorites", BROWSER_FAVORITES); KEY("HomePage", BROWSER_HOME);
    #undef KEY
    return GHOSTTY_KEY_UNIDENTIFIED;
}
static GhosttyMods key_mods(uint16_t mods) {
    return ((mods & (1 << 0)) ? GHOSTTY_MODS_SHIFT : 0) |
        ((mods & (1 << 1)) ? GHOSTTY_MODS_CTRL : 0) |
        ((mods & (1 << 2)) ? GHOSTTY_MODS_ALT : 0) |
        ((mods & (1 << 3)) ? GHOSTTY_MODS_SUPER : 0) |
        ((mods & (1 << 4)) ? GHOSTTY_MODS_CAPS_LOCK : 0) |
        ((mods & (1 << 5)) ? GHOSTTY_MODS_NUM_LOCK : 0);
}
int gmux_engine_key(GmuxEngine *e, const char *name, uint16_t physical,
    uint32_t unshifted, uint16_t consumed_mods, uint16_t mods,
    uint8_t action, const char *text, size_t len, uint8_t *out, size_t cap, size_t *written) {
    ghostty_key_encoder_set_from_terminal(e->encoder, e->terminal);
    GhosttyKeyAction ghostty_action;
    switch (action) {
        case GMUX_KEY_ACTION_PRESS: ghostty_action = GHOSTTY_KEY_ACTION_PRESS; break;
        case GMUX_KEY_ACTION_REPEAT: ghostty_action = GHOSTTY_KEY_ACTION_REPEAT; break;
        case GMUX_KEY_ACTION_RELEASE: ghostty_action = GHOSTTY_KEY_ACTION_RELEASE; break;
        default: return GHOSTTY_INVALID_VALUE;
    }
    ghostty_key_event_set_action(e->key, ghostty_action);
    ghostty_key_event_set_key(e->key, key_for(physical, name));
    ghostty_key_event_set_mods(e->key, key_mods(mods));
    ghostty_key_event_set_consumed_mods(e->key, len ? key_mods(consumed_mods & mods) : 0);
    ghostty_key_event_set_utf8(e->key, (GhosttyString){.ptr = (const uint8_t *)text, .len = len});
    ghostty_key_event_set_unshifted_codepoint(e->key,
        unshifted <= 0x10ffff && !(unshifted >= 0xd800 && unshifted <= 0xdfff) ? unshifted : 0);
    GhosttyResult result = ghostty_key_encoder_encode(e->encoder, e->key, out, cap, written);
    // A length larger than cap tells the caller to retry with that capacity.
    return result == GHOSTTY_OUT_OF_SPACE && *written > cap ? GHOSTTY_SUCCESS : result;
}
extern bool ghostty_mouse_encoder_gmux_uses_pixels(GhosttyMouseEncoder);

size_t gmux_engine_mouse(GmuxEngine *e, float x, float y, uint32_t cw, uint32_t ch,
    uint32_t subpixel_width, uint32_t subpixel_height,
    int action, int button, uint16_t mods, bool pressed, uint8_t *out, size_t cap) {
    ghostty_mouse_encoder_set_from_terminal(e->mouse_encoder, e->terminal);
    uint16_t cols = 80, rows = 24;
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols);
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ROWS, &rows);
    GhosttyMouseEncoderSize size = GHOSTTY_INIT_SIZED(GhosttyMouseEncoderSize);
    size.cell_width = cw; size.cell_height = ch;
    size.screen_width = cw * cols; size.screen_height = ch * rows;
    if (cw && ch && subpixel_width && subpixel_height && ghostty_mouse_encoder_gmux_uses_pixels(e->mouse_encoder)) {
        x = x * ((double)subpixel_width / (65536.0 * cw));
        y = y * ((double)subpixel_height / (65536.0 * ch));
        size.screen_width = ((uint64_t)subpixel_width * cols + 65535) / 65536;
        size.screen_height = ((uint64_t)subpixel_height * rows + 65535) / 65536;
    }
    ghostty_mouse_encoder_set(e->mouse_encoder, GHOSTTY_MOUSE_ENCODER_OPT_SIZE, &size);
    ghostty_mouse_encoder_set(e->mouse_encoder, GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED, &pressed);
    ghostty_mouse_event_set_position(e->mouse, (GhosttyMousePosition){x, y});
    ghostty_mouse_event_set_action(e->mouse, (GhosttyMouseAction)action);
    if (button) ghostty_mouse_event_set_button(e->mouse, (GhosttyMouseButton)button);
    else ghostty_mouse_event_clear_button(e->mouse);
    ghostty_mouse_event_set_mods(e->mouse, mods);
    size_t written = 0;
    if (ghostty_mouse_encoder_encode(e->mouse_encoder, e->mouse, out, cap, &written)) return 0;
    return written;
}

uint64_t gmux_engine_hold(const GmuxEngine *e) { return e->held ? e->hold_serial : 0; }
bool gmux_engine_history_readable(GmuxEngine *e) { return !e->held || update_pruned_rows(e); }
void gmux_engine_history_origin(GmuxEngine *e, uint64_t *published, uint64_t *live) {
    update_pruned_rows(e);
    *live = e->hold_origin + e->hold_pruned_rows;
    *published = e->held ? e->hold_origin : *live;
}
int gmux_engine_history_size(GmuxEngine *e, uint16_t *cols, size_t *rows) {
    if (e->held) {
        uint16_t screen_rows = 0;
        if (ghostty_render_state_get(e->hold_render, GHOSTTY_RENDER_STATE_DATA_COLS, cols) ||
            ghostty_render_state_get(e->hold_render, GHOSTTY_RENDER_STATE_DATA_ROWS, &screen_rows)) return -1;
        *rows = e->hold_history_rows + screen_rows;
        return 0;
    }
    return ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, cols) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_TOTAL_ROWS, rows);
}
static size_t utf8(uint32_t cp, uint8_t *out) {
    if (cp <= 0x7f) { out[0] = cp; return 1; }
    if (cp <= 0x7ff) { out[0] = 0xc0 | (cp >> 6); out[1] = 0x80 | (cp & 63); return 2; }
    if (cp <= 0xffff) { out[0] = 0xe0 | (cp >> 12); out[1] = 0x80 | ((cp >> 6)&63); out[2] = 0x80 | (cp&63); return 3; }
    out[0] = 0xf0 | (cp >> 18); out[1] = 0x80 | ((cp >> 12)&63); out[2] = 0x80 | ((cp >> 6)&63); out[3] = 0x80 | (cp&63); return 4;
}
static int grid_text(GhosttyGridRef *ref, GmuxCell *cell, uint8_t *text) {
    uint32_t cps[GMUX_GRAPHEME_MAX_CODEPOINTS];
    size_t count = 0, len = 0;
    if (ghostty_grid_ref_graphemes(ref, cps, GMUX_GRAPHEME_MAX_CODEPOINTS, &count)) return -1;
    for (size_t i=0; i<count; i++) len += utf8(cps[i], text + len);
    cell->text = text;
    cell->text_len = len;
    return 0;
}
int gmux_engine_styled_rows(GmuxEngine *e, uint32_t start, size_t rows,
    GmuxCellFn write, void *userdata, size_t cols, uint8_t *flags) {
    // Read a bounded window without moving any client's viewport. Resolve the
    // palette once for the batch, using the same rendition as viewport cells.
    if (e->held || e->appearance_error) return -1;
    uint16_t actual_cols = 0;
    size_t total = 0;
    GhosttyRenderStateColors colors = GHOSTTY_INIT_SIZED(GhosttyRenderStateColors);
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &actual_cols) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_TOTAL_ROWS, &total) ||
        cols != actual_cols || start > total || rows > total - start ||
        ghostty_render_state_get(e->render, GHOSTTY_RENDER_STATE_DATA_COLORS, &colors)) return -1;
    for (size_t index=0; index<rows; index++) {
        GhosttyGridRef ref = {0};
        GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN,
            .value.coordinate = {.x=0, .y=start + (uint32_t)index}};
        GhosttyRow row;
        bool wrapped = false;
        if (ghostty_terminal_grid_ref(e->terminal, point, &ref) ||
            ghostty_grid_ref_row(&ref, &row) || ghostty_row_get(row, GHOSTTY_ROW_DATA_WRAP, &wrapped)) return -1;
        flags[index] = wrapped;
        for (size_t x=0; x<cols; x++) {
            ref.x = x;
            uint8_t text[GMUX_GRAPHEME_MAX_BYTES];
            GmuxCell value = {0};
            GmuxCell *cell = &value;
            GhosttyCell raw;
            GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
            GhosttyStyle style = {0};
            if (ghostty_grid_ref_cell(&ref, &raw) || ghostty_grid_ref_style(&ref, &style) ||
                ghostty_cell_get(raw, GHOSTTY_CELL_DATA_WIDE, &wide)) return -1;
            GhosttyColorRgb fg = resolve_color(style.fg_color, colors.foreground, &colors);
            GhosttyColorRgb bg = resolve_color(style.bg_color, colors.background, &colors);
            GhosttyCellContentTag tag;
            if (ghostty_cell_get(raw, GHOSTTY_CELL_DATA_CONTENT_TAG, &tag)) return -1;
            if (tag == GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE) {
                uint8_t palette;
                if (ghostty_cell_get(raw, GHOSTTY_CELL_DATA_COLOR_PALETTE, &palette)) return -1;
                bg = colors.palette[palette];
            } else if (tag == GHOSTTY_CELL_CONTENT_BG_COLOR_RGB) {
                if (ghostty_cell_get(raw, GHOSTTY_CELL_DATA_COLOR_RGB, &bg)) return -1;
            }
            if (style.flags & GHOSTTY_STYLE_FLAG_INVERSE) { GhosttyColorRgb swap = fg; fg = bg; bg = swap; }
            memcpy(cell->fg, &fg, 3); memcpy(cell->bg, &bg, 3);
            cell_style(cell, &style, &colors, style.bg_color.tag != GHOSTTY_STYLE_COLOR_NONE ||
                tag == GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE || tag == GHOSTTY_CELL_CONTENT_BG_COLOR_RGB);
            if (wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) cell->flags |= 64;
            if (wide == GHOSTTY_CELL_WIDE_SPACER_HEAD) cell->flags |= 128;
            if (grid_text(&ref, cell, text) || !write(userdata, index * cols + x, cell)) return -1;
        }
    }
    return 0;
}
static int captured_row(GmuxEngine *e, size_t y, GmuxCellFn write, void *userdata, size_t cols, bool *wrapped) {
    GhosttyRow row;
    if (ghostty_render_state_get(e->hold_render, GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &e->iterator)) return -1;
    for (size_t i=0; i<=y; i++)
        if (!ghostty_render_state_row_iterator_next(e->iterator)) return -1;
    if (ghostty_render_state_row_get(e->iterator, GHOSTTY_RENDER_STATE_ROW_DATA_RAW, &row) ||
        ghostty_row_get(row, GHOSTTY_ROW_DATA_WRAP, wrapped) ||
        ghostty_render_state_row_get(e->iterator, GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &e->cells)) return -1;
    size_t x = 0;
    for (; x<cols && ghostty_render_state_row_cells_next(e->cells); x++) {
        GhosttyCell raw;
        GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
        if (ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &raw)) return -1;
        ghostty_cell_get(raw, GHOSTTY_CELL_DATA_WIDE, &wide);
        uint8_t text[GMUX_GRAPHEME_MAX_BYTES];
        GhosttyBuffer buffer = {.ptr = text, .cap = sizeof(text)};
        if (ghostty_render_state_row_cells_get(e->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8, &buffer)) return -1;
        GmuxCell cell = {.text = text, .text_len = buffer.len};
        if (wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) cell.flags = 64;
        if (wide == GHOSTTY_CELL_WIDE_SPACER_HEAD) cell.flags = 128;
        if (!write(userdata, x, &cell)) return -1;
    }
    return x == cols ? 0 : -1;
}
int gmux_engine_history_row(GmuxEngine *e, uint32_t y, GmuxCellFn write, void *userdata, size_t cols, bool *wrapped) {
    if (e->held && y >= e->hold_history_rows)
        return captured_row(e, y - e->hold_history_rows, write, userdata, cols, wrapped);
    if (e->held) {
        if (y < e->hold_pruned_rows) return -1;
        y -= e->hold_pruned_rows;
    }
    GhosttyGridRef ref = {0};
    GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {.x=0, .y=y}};
    if (ghostty_terminal_grid_ref(e->terminal, point, &ref)) return -1;
    GhosttyRow row;
    if (ghostty_grid_ref_row(&ref, &row) || ghostty_row_get(row, GHOSTTY_ROW_DATA_WRAP, wrapped)) return -1;
    for (size_t x=0; x<cols; x++) {
        ref.x = x;
        GhosttyCell raw;
        GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
        if (ghostty_grid_ref_cell(&ref, &raw)) return -1;
        ghostty_cell_get(raw, GHOSTTY_CELL_DATA_WIDE, &wide);
        uint8_t text[GMUX_GRAPHEME_MAX_BYTES];
        GmuxCell cell = {0};
        if (wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) cell.flags = 64;
        if (wide == GHOSTTY_CELL_WIDE_SPACER_HEAD) cell.flags = 128;
        if (grid_text(&ref, &cell, text) || !write(userdata, x, &cell)) return -1;
    }
    return 0;
}
static int track_selection_point(GmuxEngine *e, GhosttyTrackedGridRef *ref, GhosttyPoint point) {
    return *ref ? ghostty_tracked_grid_ref_set(*ref, e->terminal, point) :
        ghostty_terminal_grid_ref_track(e->terminal, point, ref);
}

static void clear_selection_bounds(GmuxEngine *e) {
    ghostty_tracked_grid_ref_free(e->selection_start); e->selection_start=NULL;
    ghostty_tracked_grid_ref_free(e->selection_end); e->selection_end=NULL;
}

static GhosttyPoint selection_point(uint64_t index, uint16_t cols) {
    return (GhosttyPoint){.tag=GHOSTTY_POINT_TAG_SCREEN,
        .value.coordinate={(uint16_t)(index % cols), (uint32_t)(index / cols)}};
}
static int selection_unit(GmuxEngine *e, uint64_t from, uint64_t toward, uint16_t cols,
    uint8_t mode, SelectionBounds *out, bool *empty) {
    SelectionCache *cache = &e->selection_cache;
    *empty = false;
    if ((cache->valid & 1) && from >= cache->anchor.start && from <= cache->anchor.end) {
        *out = cache->anchor; *empty = cache->anchor_empty; return GHOSTTY_SUCCESS;
    }
    if ((cache->valid & 2) && from >= cache->current.start && from <= cache->current.end) {
        *out = cache->current; *empty = cache->current_empty; return GHOSTTY_SUCCESS;
    }
    GhosttyGridRef ref = {0};
    if (ghostty_terminal_grid_ref(e->terminal, selection_point(from, cols), &ref)) return GHOSTTY_INVALID_VALUE;
    GhosttySelection selection = {0};
    GhosttyResult result;
    if (mode == 1) {
        GhosttyTerminalSelectWordBetweenOptions options = GHOSTTY_INIT_SIZED(GhosttyTerminalSelectWordBetweenOptions);
        options.start = ref;
        if (ghostty_terminal_grid_ref(e->terminal, selection_point(toward, cols), &options.end)) return GHOSTTY_INVALID_VALUE;
        result = ghostty_terminal_select_word_between(e->terminal, &options, &selection);
    } else {
        GhosttyTerminalSelectLineOptions options = GHOSTTY_INIT_SIZED(GhosttyTerminalSelectLineOptions);
        // An explicit empty trim set preserves wrapped lines of written spaces.
        const uint32_t no_trim = 0;
        options.whitespace = &no_trim;
        options.ref = ref;
        result = ghostty_terminal_select_line(e->terminal, &options, &selection);
        if (result == GHOSTTY_NO_VALUE) {
            selection.start = selection.end = ref;
            *empty = true;
            result = GHOSTTY_SUCCESS;
        }
    }
    if (result) return result;
    GhosttyPointCoordinate start, end;
    if (ghostty_terminal_point_from_grid_ref(e->terminal, &selection.start, GHOSTTY_POINT_TAG_SCREEN, &start) ||
        ghostty_terminal_point_from_grid_ref(e->terminal, &selection.end, GHOSTTY_POINT_TAG_SCREEN, &end))
        return GHOSTTY_INVALID_VALUE;
    if (mode == 2) { start.x = 0; end.x = cols - 1; }
    *out = (SelectionBounds){(uint64_t)start.y * cols + start.x, (uint64_t)end.y * cols + end.x};
    return GHOSTTY_SUCCESS;
}
int gmux_engine_select(GmuxEngine *e, uint16_t sx, uint32_t sy, uint16_t ex, uint32_t ey, uint8_t mode) {
    GhosttyPoint start = {.tag=GHOSTTY_POINT_TAG_SCREEN, .value.coordinate={sx,sy}};
    GhosttyPoint end = {.tag=GHOSTTY_POINT_TAG_SCREEN, .value.coordinate={ex,ey}};
    GhosttyTerminalScreen screen;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) || mode > 3) return -1;
    if ((e->selection_start || e->selection_anchor) &&
        (e->selection_screen != screen || e->selection_rectangle != (mode == 3))) gmux_engine_clear_selection(e);
    e->selection_screen = screen;
    e->selection_rectangle = mode == 3;
    if (mode == 0 || mode == 3) {
        if (!e->selection_start && track_selection_point(e, &e->selection_start, start)) return -1;
        return track_selection_point(e, &e->selection_end, end);
    }
    // Track the click separately so reversal and reflow retain its complete unit.
    if (!e->selection_anchor && track_selection_point(e, &e->selection_anchor, start)) return -1;
    GhosttyPointCoordinate anchor;
    uint16_t cols = 0;
    if (ghostty_tracked_grid_ref_point(e->selection_anchor, GHOSTTY_POINT_TAG_SCREEN, &anchor) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols) || !cols || ex >= cols) return -1;
    SelectionCache *cache = &e->selection_cache;
    if (cache->generation != e->text_generation || cache->mode != mode) {
        cache->generation = e->text_generation;
        cache->mode = mode;
        cache->valid = 0;
    }
    uint64_t origin = (uint64_t)anchor.y * cols + anchor.x;
    uint64_t endpoint = (uint64_t)ey * cols + ex;
    SelectionBounds a, b;
    bool a_empty, b_empty;
    int result = selection_unit(e, origin, endpoint, cols, mode, &a, &a_empty);
    if (!result) {
        cache->anchor = a; cache->anchor_empty = a_empty; cache->valid |= 1;
        result = selection_unit(e, endpoint, origin, cols, mode, &b, &b_empty);
    }
    if (result == GHOSTTY_NO_VALUE ||
        (!result && a_empty && b_empty && a.start == b.start)) {
        // Empty rows extend line drags, but cannot start a selection alone.
        // Retain the tracked click for the next drag movement.
        clear_selection_bounds(e);
        return 0;
    }
    if (result) return -1;
    cache->current = b; cache->current_empty = b_empty; cache->valid |= 2;
    start = selection_point(a.start < b.start ? a.start : b.start, cols);
    end = selection_point(a.end > b.end ? a.end : b.end, cols);
    if (endpoint < origin) {
        GhosttyPoint swap = start; start = end; end = swap;
    }
    if (track_selection_point(e, &e->selection_start, start)) return -1;
    return track_selection_point(e, &e->selection_end, end);
}
int gmux_engine_select_all(GmuxEngine *e) {
    GhosttySelection selection = {0};
    GhosttyResult result = ghostty_terminal_select_all(e->terminal, &selection);
    if (result == GHOSTTY_NO_VALUE) {
        gmux_engine_clear_selection(e);
        return 0;
    }
    GhosttyPointCoordinate start, end;
    if (result ||
        ghostty_terminal_point_from_grid_ref(e->terminal, &selection.start, GHOSTTY_POINT_TAG_SCREEN, &start) ||
        ghostty_terminal_point_from_grid_ref(e->terminal, &selection.end, GHOSTTY_POINT_TAG_SCREEN, &end)) return -1;
    gmux_engine_clear_selection(e);
    return gmux_engine_select(e, start.x, start.y, end.x, end.y, 0);
}

int gmux_engine_adjust_selection(GmuxEngine *e, uint8_t adjustment) {
    static const GhosttySelectionAdjust operations[] = {
        GHOSTTY_SELECTION_ADJUST_LEFT, GHOSTTY_SELECTION_ADJUST_RIGHT,
        GHOSTTY_SELECTION_ADJUST_UP, GHOSTTY_SELECTION_ADJUST_DOWN,
        GHOSTTY_SELECTION_ADJUST_HOME, GHOSTTY_SELECTION_ADJUST_END,
        GHOSTTY_SELECTION_ADJUST_PAGE_UP, GHOSTTY_SELECTION_ADJUST_PAGE_DOWN,
        GHOSTTY_SELECTION_ADJUST_BEGINNING_OF_LINE, GHOSTTY_SELECTION_ADJUST_END_OF_LINE,
    };
    if (adjustment >= sizeof(operations) / sizeof(operations[0])) return -1;
    GhosttyTerminalScreen screen;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen)) return -1;
    // A screen switch or history pruning can race a frontend key event.
    GhosttySelection selection = {.rectangle = e->selection_rectangle};
    if (screen != e->selection_screen || !e->selection_start || !e->selection_end ||
        ghostty_tracked_grid_ref_snapshot(e->selection_start, &selection.start) ||
        ghostty_tracked_grid_ref_snapshot(e->selection_end, &selection.end)) return 0;

    GhosttyPoint end = {.tag = GHOSTTY_POINT_TAG_SCREEN};
    GhosttyTerminalScrollbar bar;
    if (ghostty_terminal_selection_adjust(e->terminal, &selection, operations[adjustment]) ||
        ghostty_terminal_point_from_grid_ref(e->terminal, &selection.end, end.tag, &end.value.coordinate) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &bar) ||
        track_selection_point(e, &e->selection_end, end)) return -1;
    ghostty_tracked_grid_ref_free(e->selection_anchor);
    e->selection_anchor = NULL;
    e->selection_cache.valid = 0;
    uint64_t row = end.value.coordinate.y;
    if (row < bar.offset) gmux_engine_scroll_to(e, row);
    else if (row >= bar.offset + bar.len) gmux_engine_scroll_to(e, row + 1 - bar.len);
    return 0;
}

void gmux_engine_clear_selection(GmuxEngine *e) {
    e->selection_cache.valid = 0;
    clear_selection_bounds(e);
    ghostty_tracked_grid_ref_free(e->selection_anchor); e->selection_anchor=NULL;
}
int gmux_engine_selection(GmuxEngine *e, uint64_t *start, uint64_t *end, bool *rectangle) {
    GhosttyTerminalScreen screen;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) || screen != e->selection_screen) return -1;
    if (!e->selection_start || !e->selection_end) return -1;
    GhosttyPointCoordinate a,b; uint16_t cols=0;
    if (ghostty_tracked_grid_ref_point(e->selection_start, GHOSTTY_POINT_TAG_SCREEN, &a) ||
        ghostty_tracked_grid_ref_point(e->selection_end, GHOSTTY_POINT_TAG_SCREEN, &b) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols)) return -1;
    *rectangle = e->selection_rectangle;
    if (*rectangle) {
        uint16_t left = a.x < b.x ? a.x : b.x, right = a.x > b.x ? a.x : b.x;
        uint32_t top = a.y < b.y ? a.y : b.y, bottom = a.y > b.y ? a.y : b.y;
        a = (GhosttyPointCoordinate){left, top}; b = (GhosttyPointCoordinate){right, bottom};
    }
    *start = (uint64_t)a.y*cols+a.x; *end=(uint64_t)b.y*cols+b.x;
    if (*start > *end) { uint64_t swap=*start; *start=*end; *end=swap; }
    return 0;
}
int gmux_engine_selection_origin(GmuxEngine *e, uint64_t *origin) {
    GhosttyTerminalScreen screen;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) || screen != e->selection_screen) return -1;
    GhosttyTrackedGridRef ref = e->selection_anchor ? e->selection_anchor : e->selection_start;
    GhosttyPointCoordinate point;
    uint16_t cols = 0;
    if (!ref || ghostty_tracked_grid_ref_point(ref, GHOSTTY_POINT_TAG_SCREEN, &point) ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols)) return -1;
    *origin = (uint64_t)point.y * cols + point.x;
    return 0;
}
// The pinned formatter defers unwritten trailing cells even with trim=false.
// Restore just that physical padding; Ghostty still formats all text/graphemes.
static int rectangle_padding(GhosttyGridRef ref, uint16_t left, uint16_t right, size_t *padding) {
    *padding = 0;
    for (uint32_t x = (uint32_t)right + 1; x > left;) {
        ref.x = --x;
        GhosttyCell cell;
        GhosttyCellWide wide;
        bool text;
        if (ghostty_grid_ref_cell(&ref, &cell) ||
            ghostty_cell_get(cell, GHOSTTY_CELL_DATA_WIDE, &wide) ||
            ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_TEXT, &text)) return -1;
        if (text || wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) break;
        (*padding)++;
    }
    return 0;
}
// Isolate unwritten default cells from the pinned styled formatter's deferred
// blanks, which otherwise inherit the preceding background or link. This only
// splits formatter ranges; Ghostty still emits every grapheme and CSS style.
static int format_copy_range(GhosttyTerminal terminal, GhosttyFormatter formatter, bool html,
    const GhosttySelection *selection, GhosttyWriter writer, uint16_t cols,
    uint64_t start, uint64_t end) {
    if (!html) return format_terminal_range(formatter, selection, writer);
    GhosttySelection range = *selection;
    GhosttyGridRef previous = selection->start;
    bool styled = false, written = false;
    GhosttyCell glyph = {0};
    for (uint32_t y = start / cols; y <= end / cols; y++) {
        uint16_t left = y == start / cols ? start % cols : 0;
        uint16_t right = y == end / cols ? (uint16_t)(end % cols) : (uint16_t)(cols - 1);
        GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {left, y}};
        GhosttyGridRef ref = {0};
        GhosttyCell cell;
        GhosttyCellWide wide;
        if (ghostty_terminal_grid_ref(terminal, point, &ref) || ghostty_grid_ref_cell(&ref, &cell) ||
            ghostty_cell_get(cell, GHOSTTY_CELL_DATA_WIDE, &wide)) return -1;
        // The formatter includes the complete wide glyph at a left edge.
        if (left && wide == GHOSTTY_CELL_WIDE_SPACER_TAIL) left--;
        for (uint32_t x = left; x <= right; x++) {
            ref.x = x;
            bool text, styling;
            if (ghostty_grid_ref_cell(&ref, &cell) ||
                ghostty_cell_get(cell, GHOSTTY_CELL_DATA_WIDE, &wide) ||
                ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_TEXT, &text) ||
                ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_STYLING, &styling)) return -1;
            if (wide == GHOSTTY_CELL_WIDE_NARROW || wide == GHOSTTY_CELL_WIDE_WIDE) {
                bool linked = false;
                if (!text && !styling && written && !styled &&
                    ghostty_cell_get(glyph, GHOSTTY_CELL_DATA_HAS_HYPERLINK, &linked)) return -1;
                if (!text && !styling && (styled || linked)) {
                    range.end = previous;
                    if (format_terminal_range(formatter, &range, writer)) return -1;
                    range.start = ref;
                }
                styled = styling;
                written = text;
                glyph = cell;
            }
            previous = ref;
        }
    }
    range.end = selection->end;
    return format_terminal_range(formatter, &range, writer);
}
int gmux_engine_export(GmuxEngine *e, uint64_t start, uint64_t end, bool ansi,
    bool unwrap, GmuxWriterFn write, void *userdata) {
    uint16_t cols;
    size_t rows;
    GhosttySelection selection = {0};
    if (e->held || !write || gmux_engine_history_size(e, &cols, &rows) || !cols ||
        start > end || end / cols >= rows || end / cols > UINT32_MAX ||
        ghostty_terminal_grid_ref(e->terminal, selection_point(start, cols), &selection.start) ||
        ghostty_terminal_grid_ref(e->terminal, selection_point(end, cols), &selection.end)) return -1;
    GhosttyFormatter formatter;
    GhosttyFormatterFormat emit = ansi ? GHOSTTY_FORMATTER_FORMAT_VT : GHOSTTY_FORMATTER_FORMAT_PLAIN;
    if (formatter_new(NULL, e->terminal, emit, unwrap, true, &formatter)) return -1;
    GhosttyWriter writer = {.write = write, .userdata = userdata};
    int result = format_terminal_range(formatter, &selection, writer);
    ghostty_formatter_free(formatter);
    return result;
}

int gmux_engine_copy(GmuxEngine *e, bool html, GmuxWriterFn write,
    void *userdata, GmuxCopyColors *colors) {
    uint64_t start, end;
    bool rectangle;
    if (!write) return -1;
    if (html) {
        GhosttyTerminalModeConfig reverse = {.mode = GHOSTTY_MODE_REVERSE_COLORS};
        if (!colors ||
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLOR_FOREGROUND, colors->foreground) ||
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLOR_BACKGROUND, colors->background) ||
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLOR_PALETTE, colors->palette) ||
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_MODE, &reverse)) return -1;
        // The color getters do not apply whole-screen reverse video. Match
        // render-state defaults without changing explicit cell/palette colors.
        if (reverse.value) {
            uint8_t swap[3];
            memcpy(swap, colors->foreground, sizeof(swap));
            memcpy(colors->foreground, colors->background, sizeof(swap));
            memcpy(colors->background, swap, sizeof(swap));
        }
    }
    if (gmux_engine_selection(e, &start, &end, &rectangle)) return 0;
    GhosttySelection selection = {0};
    selection.rectangle = rectangle;
    GhosttyFormatterFormat emit = html ? GHOSTTY_FORMATTER_FORMAT_HTML : GHOSTTY_FORMATTER_FORMAT_PLAIN;
    GhosttyWriter writer = {.write = write, .userdata = userdata};
    uint16_t cols;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols) || !cols) return -1;
    GhosttyFormatter formatter;
    if (formatter_new(NULL, e->terminal, emit, !rectangle, !rectangle, &formatter)) return -1;
    int result = -1;
    if (!rectangle) {
        if (ghostty_terminal_grid_ref(e->terminal, selection_point(start, cols), &selection.start) ||
            ghostty_terminal_grid_ref(e->terminal, selection_point(end, cols), &selection.end)) goto done;
        result = format_copy_range(e->terminal, formatter, html, &selection, writer, cols, start, end);
        goto done;
    }
    const uint16_t left = start % cols, right = end % cols;
    const uint32_t bottom = end / cols;
    uint8_t spaces[128];
    memset(spaces, ' ', sizeof(spaces));
    for (uint32_t y = start / cols;; y++) {
        GhosttyPoint point = {.tag=GHOSTTY_POINT_TAG_SCREEN, .value.coordinate={left,y}};
        if (ghostty_terminal_grid_ref(e->terminal, point, &selection.start)) goto done;
        selection.end = selection.start;
        selection.end.x = right;
        size_t padding;
        if (rectangle_padding(selection.end, left, right, &padding) ||
            format_copy_range(e->terminal, formatter, html, &selection, writer, cols,
                (uint64_t)y * cols + left, (uint64_t)y * cols + right)) goto done;
        while (padding) {
            size_t n = padding < sizeof(spaces) ? padding : sizeof(spaces);
            if (!write(userdata, spaces, n)) goto done;
            padding -= n;
        }
        if (y == bottom) break;
        if (!write(userdata, (const uint8_t *)"\n", 1)) goto done;
    }
    result = 0;
done:
    ghostty_formatter_free(formatter);
    return result;
}

void gmux_engine_links(GmuxEngine *e, GmuxLinkFn visit, void *userdata) {
    const Links *links=e->held ? &e->held_links : &e->links;
    for (size_t i=0; i<links->targets_len; i++) {
        const LinkTarget *target=&links->targets[i];
        visit(userdata, 0, 0, (uint32_t)i, links->bytes+target->offset, target->len);
    }
    for (size_t i=0; i<links->spans_len; i++) {
        const LinkSpan *span=&links->spans[i];
        visit(userdata, span->start, span->end, span->target, NULL, 0);
    }
}

uint64_t gmux_engine_links_revision(GmuxEngine *e) {
    return (e->held ? &e->held_links : &e->links)->revision;
}
