// Private semantic shell support. Only libghostty parses OSC 133.
#define PROMPT_LIMIT 2048u

static bool shell_primary(GmuxEngine *e) {
    GhosttyTerminalScreen screen;
    return !ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) &&
        screen == GHOSTTY_TERMINAL_SCREEN_PRIMARY;
}

static PromptAnchor *shell_prompt(GmuxEngine *e, size_t i) {
    return &e->prompts[(e->prompt_head + i) % e->prompt_capacity];
}

static void shell_prompt_clear(PromptAnchor *prompt) {
    ghostty_tracked_grid_ref_free(prompt->point);
    ghostty_tracked_grid_ref_free(prompt->end);
    *prompt = (PromptAnchor){0};
}

static bool shell_grow_prompts(GmuxEngine *e) {
    size_t capacity = e->prompt_capacity ? e->prompt_capacity * 2 : 32;
    PromptAnchor *prompts = calloc(capacity, sizeof(*prompts));
    if (!prompts) return false;
    for (size_t i = 0; i < e->prompt_count; i++) prompts[i] = *shell_prompt(e, i);
    free(e->prompts);
    e->prompts = prompts;
    e->prompt_capacity = capacity;
    e->prompt_head = 0;
    return true;
}

static void shell_output_clear(OutputAnchor *anchor) {
    ghostty_tracked_grid_ref_free(anchor->point);
    ghostty_tracked_grid_ref_free(anchor->guard);
    *anchor = (OutputAnchor){0};
}

static bool shell_output_snapshot(OutputAnchor *anchor, GhosttyGridRef *out) {
    if (!anchor->point) return false;
    GhosttyGridRef guard = {0};
    if (!ghostty_tracked_grid_ref_snapshot(anchor->point, out) &&
        !ghostty_tracked_grid_ref_snapshot(anchor->guard, &guard) &&
        !(out->node == guard.node && out->x == guard.x && out->y == guard.y)) return true;
    shell_output_clear(anchor);
    return false;
}

static bool shell_prompt_valid(GhosttyTrackedGridRef anchor) {
    GhosttyGridRef ref = {0};
    GhosttyRow row;
    GhosttyRowSemanticPrompt kind;
    return !ghostty_tracked_grid_ref_snapshot(anchor, &ref) &&
        !ghostty_grid_ref_row(&ref, &row) &&
        !ghostty_row_get(row, GHOSTTY_ROW_DATA_SEMANTIC_PROMPT, &kind) &&
        kind == GHOSTTY_ROW_SEMANTIC_PROMPT;
}

static bool shell_output_owned(GmuxEngine *e, OutputAnchor *anchor) {
    if (anchor->prompt_id && e->prompt_count) {
        // IDs stay ordered as the prompt ring grows, prunes, or rewinds. This
        // checks command identity without reading text or polling other views.
        size_t lo = 0, hi = e->prompt_count;
        while (lo < hi) {
            size_t mid = lo + (hi - lo) / 2;
            if (shell_prompt(e, mid)->id < anchor->prompt_id) lo = mid + 1;
            else hi = mid;
        }
        if (lo < e->prompt_count && shell_prompt(e, lo)->id == anchor->prompt_id) {
            // Erasing active rows can leave their tracked cells and IDs in
            // place. Validate the owning prompt only on selection requests.
            return shell_prompt_valid(shell_prompt(e, lo)->point);
        }
        if (anchor->prompt_id >= shell_prompt(e, 0)->id) return false;
    }
    // Output older than the bounded prompt index can still be selected. After
    // a rewrite, its ownership is ambiguous, so discard the captured target.
    return anchor->rewrite == e->prompt_rewrites;
}

static bool shell_output_get(GmuxEngine *e, OutputAnchor *anchor, GhosttyGridRef *out) {
    if (shell_output_owned(e, anchor)) return shell_output_snapshot(anchor, out);
    shell_output_clear(anchor);
    return false;
}

static void shell_output_end_clear(GmuxEngine *e) {
    ghostty_tracked_grid_ref_free(e->output_end.point);
    e->output_end = (OutputEnd){0};
}

static void shell_clear(GmuxEngine *e) {
    for (size_t i = 0; i < e->prompt_count; i++) shell_prompt_clear(shell_prompt(e, i));
    shell_output_end_clear(e);
    free(e->prompts); e->prompts = NULL;
    e->prompt_head = e->prompt_count = e->prompt_capacity = 0;
    shell_output_clear(&e->output);
    shell_output_clear(&e->completed_output);
    e->prompt_rewrites++;
    e->auxiliary_prompt = e->output_open = e->prompt_executed = false;
}

typedef struct { bool wrapped, prompt, input; } InputRow;

static InputRow shell_row(GmuxEngine *e, uint32_t y) {
    GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {0, y}};
    GhosttyGridRef ref = {0};
    GhosttyRow row;
    GhosttyCell cell;
    GhosttyRowSemanticPrompt kind = GHOSTTY_ROW_SEMANTIC_NONE;
    GhosttyCellSemanticContent content = GHOSTTY_CELL_SEMANTIC_OUTPUT;
    InputRow result = {0};
    if (ghostty_terminal_grid_ref(e->terminal, point, &ref) || ghostty_grid_ref_row(&ref, &row) ||
        ghostty_grid_ref_cell(&ref, &cell)) return result;
    ghostty_row_get(row, GHOSTTY_ROW_DATA_WRAP_CONTINUATION, &result.wrapped);
    ghostty_row_get(row, GHOSTTY_ROW_DATA_SEMANTIC_PROMPT, &kind);
    ghostty_cell_get(cell, GHOSTTY_CELL_DATA_SEMANTIC_CONTENT, &content);
    result.prompt = kind == GHOSTTY_ROW_SEMANTIC_PROMPT;
    result.input = kind != GHOSTTY_ROW_SEMANTIC_NONE || content != GHOSTTY_CELL_SEMANTIC_OUTPUT;
    return result;
}

// Find the first screen row of input that a program may still hold, and whether
// it is the newest prompt in the index.
static uint32_t shell_input_row(GmuxEngine *e, bool *prompt) {
    uint16_t cursor = 0;
    size_t history = 0;
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_CURSOR_Y, &cursor);
    ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS, &history);
    uint32_t y = history + cursor;
    // Bash can run the first commands of a paste and then ask for more input at
    // a secondary prompt, so a command that started does not end the prompt.
    bool open = gmux_engine_cursor_at_prompt(e);
    if (open && e->prompt_count) {
        GhosttyTrackedGridRef anchor = shell_prompt(e, e->prompt_count - 1)->point;
        GhosttyPointCoordinate start;
        *prompt = shell_prompt_valid(anchor) &&
            !ghostty_tracked_grid_ref_point(anchor, GHOSTTY_POINT_TAG_SCREEN, &start) && start.y <= y;
        if (*prompt) return start.y;
    }
    // A redraw or a retention limit can discard the row that starts the prompt.
    // The rows after it still belong to the prompt. Otherwise, only the cursor's
    // line can hold input. Output can make that line long, so stop at the screen.
    InputRow row = shell_row(e, y);
    while (y && !(open && row.prompt)) {
        InputRow above = shell_row(e, y - 1);
        if (!(open && above.input) && !(row.wrapped && y > history)) break;
        row = above;
        y--;
    }
    return y;
}

// Forget every command except an open prompt that stays on screen.
static void shell_clear_above(GmuxEngine *e, bool prompt) {
    PromptAnchor kept = {0};
    bool auxiliary = e->auxiliary_prompt, executed = e->prompt_executed;
    if (prompt) kept = *shell_prompt(e, --e->prompt_count);
    shell_clear(e);
    if (!prompt) return;
    // The output before the prompt is gone, and so is its end.
    ghostty_tracked_grid_ref_free(kept.end);
    kept.end = NULL;
    if (!shell_grow_prompts(e)) { shell_prompt_clear(&kept); return; }
    e->prompts[0] = kept;
    e->prompt_count = 1;
    e->auxiliary_prompt = auxiliary;
    e->prompt_executed = executed;
}

static void shell_prune(GmuxEngine *e) {
    // Discarded prefixes cost O(discarded anchors), amortized over output.
    // has_value does not extract cells or decompress retained history.
    while (e->prompt_count) {
        bool discard = !ghostty_tracked_grid_ref_has_value(shell_prompt(e, 0)->point);
        if (!discard && e->prompt_count > 1) {
            // Erasing a partial page can clamp erased pins to its first cell
            // instead of invalidating them. Collapse that discarded prefix.
            // Snapshots compare opaque coordinates without reading page text.
            GhosttyGridRef a = {0};
            GhosttyGridRef b = {0};
            discard = !ghostty_tracked_grid_ref_snapshot(shell_prompt(e, 0)->point, &a) &&
                !ghostty_tracked_grid_ref_snapshot(shell_prompt(e, 1)->point, &b) &&
                a.node == b.node && a.y == b.y;
        }
        if (!discard) break;
        shell_prompt_clear(shell_prompt(e, 0));
        e->prompt_head = (e->prompt_head + 1) % e->prompt_capacity;
        e->prompt_count--;
    }
    if (!e->prompt_count) {
        free(e->prompts); e->prompts = NULL;
        e->prompt_head = e->prompt_capacity = 0;
    }
    GhosttyGridRef ref = {0};
    shell_output_snapshot(&e->output, &ref);
    shell_output_snapshot(&e->completed_output, &ref);
}

static void shell_finish_output(GmuxEngine *e) {
    if (!e->output_open) return;
    OutputAnchor previous = e->completed_output;
    e->completed_output = e->output;
    e->output = previous;
    e->output_open = false;
}

static int shell_track(GmuxEngine *e, GhosttyTrackedGridRef *ref, GhosttyPoint point) {
    return *ref ? ghostty_tracked_grid_ref_set(*ref, e->terminal, point) :
        ghostty_terminal_grid_ref_track(e->terminal, point, ref);
}

// The first prompt below a screen row, without scanning history or its output.
static size_t shell_prompt_below(GmuxEngine *e, uint32_t y) {
    size_t lo = 0, hi = e->prompt_count;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        GhosttyPointCoordinate p;
        if (ghostty_tracked_grid_ref_point(shell_prompt(e, mid)->point,
            GHOSTTY_POINT_TAG_SCREEN, &p) || p.y <= y) lo = mid + 1;
        else hi = mid;
    }
    return lo;
}

static int shell_output_track(GmuxEngine *e, OutputAnchor *anchor, GhosttyPoint point) {
    uint16_t cols = 0;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols)) {
        shell_output_clear(anchor);
        return -1;
    }
    // Prefer a preceding cell. A guard in unwritten trailing space can merge
    // with the target when a short line reflows to one column.
    // Keep active coordinates for callbacks so tracking never walks history.
    GhosttyPoint guard = point;
    if (guard.value.coordinate.x) {
        guard.value.coordinate.x--;
    } else if (guard.value.coordinate.y) {
        guard.value.coordinate.y--;
    } else {
        size_t total = 0;
        uint16_t rows = 0;
        int result = point.tag == GHOSTTY_POINT_TAG_ACTIVE ?
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_ROWS, &rows) :
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_TOTAL_ROWS, &total);
        if (result) { shell_output_clear(anchor); return -1; }
        if (rows > 1 || total > 1) guard.value.coordinate.y++;
        else if (cols > 1) guard.value.coordinate.x++;
        else { shell_output_clear(anchor); return 1; }
    }
    int result = shell_track(e, &anchor->point, point);
    if (!result) result = shell_track(e, &anchor->guard, guard);
    if (result) { shell_output_clear(anchor); return result; }
    anchor->prompt_id = 0;
    anchor->rewrite = e->prompt_rewrites;
    anchor->continued = anchor->secondary = false;
    if (point.tag == GHOSTTY_POINT_TAG_ACTIVE) {
        if (e->prompt_count) anchor->prompt_id = shell_prompt(e, e->prompt_count - 1)->id;
    } else {
        // Context-menu coordinates may refer to any retained command. Find
        // its preceding primary prompt.
        size_t lo = shell_prompt_below(e, point.value.coordinate.y);
        // Erased prompt rows may still be indexed. A new capture there uses
        // the current rewrite epoch instead of adopting that obsolete owner.
        if (lo && shell_prompt_valid(shell_prompt(e, lo - 1)->point))
            anchor->prompt_id = shell_prompt(e, lo - 1)->id;
    }
    return result;
}

static bool shell_has_text(const GhosttyGridRef *ref) {
    GhosttyCell cell;
    bool text = false;
    return !ghostty_grid_ref_cell(ref, &cell) &&
        !ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_TEXT, &text) && text;
}

// Blank and erased cells also count as output.
static bool shell_output_cell(const GhosttyGridRef *ref) {
    GhosttyCell cell;
    GhosttyCellSemanticContent content;
    return ghostty_grid_ref_cell(ref, &cell) ||
        ghostty_cell_get(cell, GHOSTTY_CELL_DATA_SEMANTIC_CONTENT, &content) ||
        content == GHOSTTY_CELL_SEMANTIC_OUTPUT;
}

static uint32_t shell_character(const GhosttyGridRef *ref) {
    GhosttyCell cell;
    uint32_t character = 0;
    if (ghostty_grid_ref_cell(ref, &cell) ||
        ghostty_cell_get(cell, GHOSTTY_CELL_DATA_CODEPOINT, &character)) return 0;
    return character;
}

// Remember where the command stopped writing. Prompt hooks print after this, and
// libghostty does not tell their text from the output.
static void shell_output_end(GmuxEngine *e, GhosttyPoint point) {
    if (e->output_end.set) return; // the prompt hook repeats the marker
    e->output_end = (OutputEnd){.point = e->output_end.point};
    // Prefer a cell with text, which reflow cannot merge into another. The cursor
    // can also be on the last cell, or have moved back over the text.
    uint16_t cols = 0, cursor = point.value.coordinate.x;
    GhosttyGridRef ref = {0};
    bool text = false;
    if (!ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols) &&
        !ghostty_terminal_grid_ref(e->terminal, point, &ref)) {
        for (ref.x = cols; !text && ref.x > cursor;) {
            ref.x--;
            text = shell_has_text(&ref);
        }
    }
    if (text) {
        point.value.coordinate.x = ref.x;
        ref.x = cursor;
        e->output_end.returned = true;
        e->output_end.column = cursor;
        e->output_end.cols = cols;
        e->output_end.character = shell_character(&ref);
    } else if (cursor) point.value.coordinate.x--;
    else e->output_end.before = true;
    e->output_end.set = !shell_track(e, &e->output_end.point, point);
}

// Leave out text that a hook or Zsh's end-of-line mark has written over.
static void shell_output_end_check(GmuxEngine *e) {
    GhosttyGridRef ref = {0};
    uint16_t cols = 0;
    if (!e->output_end.set || !e->output_end.returned ||
        ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols) ||
        ghostty_tracked_grid_ref_snapshot(e->output_end.point, &ref)) return;
    // A reflow can move other text to this column, but not to the first one.
    if (e->output_end.column && e->output_end.cols != cols) return;
    ref.x = e->output_end.column;
    if (shell_character(&ref) == e->output_end.character) return;
    // The first cell stays on this row through a reflow.
    if (ref.x) ref.x--;
    else e->output_end.before = true;
    GhosttyPoint row = {.tag = GHOSTTY_POINT_TAG_SCREEN};
    e->output_end.returned = false;
    e->output_end.set = !ghostty_terminal_point_from_grid_ref(
        e->terminal, &ref, row.tag, &row.value.coordinate) &&
        !shell_track(e, &e->output_end.point, row);
}

// Report every marker, even while a program has left the alternate screen on.
static void shell_lifecycle(GmuxEngine *e, const GhosttyTerminalSemanticPrompt *event) {
    GmuxCommandEvent report = {.has_exit_code = event->has_exit_code, .exit_code = event->exit_code};
    switch (event->kind) {
    case GHOSTTY_SEMANTIC_PROMPT_PROMPT_START:
        if (event->prompt_kind == GHOSTTY_SEMANTIC_PROMPT_PROMPT_RIGHT) return;
        report.kind = event->prompt_kind == GHOSTTY_SEMANTIC_PROMPT_PROMPT_PRIMARY ? 1 : 5;
        break;
    case GHOSTTY_SEMANTIC_PROMPT_INPUT_START: report.kind = 2; break;
    case GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START: report.kind = 3; break;
    case GHOSTTY_SEMANTIC_PROMPT_COMMAND_END: report.kind = 4; break;
    default: return;
    }
    e->callback(e->userdata, 8, (const uint8_t *)&report, sizeof(report));
}

static void semantic_prompt(GhosttyTerminal terminal, void *ud,
    const GhosttyTerminalSemanticPrompt *event) {
    GmuxEngine *e = ud;
    shell_lifecycle(e, event);
    if (!shell_primary(e)) return;
    GmuxCommandEvent report = {0};
    uint16_t x = 0, y = 0;
    ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_CURSOR_X, &x);
    ghostty_terminal_get(terminal, GHOSTTY_TERMINAL_DATA_CURSOR_Y, &y);
    GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_ACTIVE, .value.coordinate = {x, y}};
    switch (event->kind) {
    case GHOSTTY_SEMANTIC_PROMPT_PROMPT_START:
        e->auxiliary_prompt = event->prompt_kind != GHOSTTY_SEMANTIC_PROMPT_PROMPT_PRIMARY;
        if (e->auxiliary_prompt) {
            e->output.secondary |= e->output_open;
            return;
        }
        shell_finish_output(e);
        point.value.coordinate.x = 0;
        GhosttyPointCoordinate previous;
        bool previous_active = e->prompt_count && !ghostty_tracked_grid_ref_point(
            shell_prompt(e, e->prompt_count - 1)->point, GHOSTTY_POINT_TAG_ACTIVE, &previous);
        bool same_row = previous_active && previous.y == y;
        bool drawn = x && e->prompt_open && previous_active && previous.y < y &&
            shell_prompt_valid(shell_prompt(e, e->prompt_count - 1)->point);
        e->prompt_open = !x;
        if (drawn) {
            // Zsh adds this marker after it has drawn a prompt of several lines.
            // Keep the first line, since a redraw can move the prompt back up.
            report.kind = 1;
            break;
        }
        // An erased screen can be repainted below the former prompt, too.
        // Check only its active row, never a retained history page, so older
        // captured targets outside the index also see this rewrite epoch.
        bool rewritten = previous_active && (same_row ? e->prompt_executed :
            !shell_prompt_valid(shell_prompt(e, e->prompt_count - 1)->point));
        // A shell can clear/redraw above its former prompt. Remove superseded
        // active-area anchors so the retained index stays ordered. Each anchor
        // is released once; history pages are never visited here.
        while (!same_row && e->prompt_count &&
            !ghostty_tracked_grid_ref_point(shell_prompt(e, e->prompt_count - 1)->point, GHOSTTY_POINT_TAG_ACTIVE, &previous) &&
            previous.y >= y) {
            PromptAnchor *superseded = shell_prompt(e, e->prompt_count - 1);
            if (superseded->end && !e->prompt_executed && !e->output_end.set) {
                // The redrawn prompt still follows the same output.
                GhosttyTrackedGridRef spare = e->output_end.point;
                e->output_end = (OutputEnd){.point = superseded->end, .set = true, .before = superseded->end_before};
                superseded->end = spare;
            }
            shell_prompt_clear(superseded);
            e->prompt_count--;
            rewritten = true;
        }
        shell_output_end_check(e);
        // Drop an end that nothing was printed after, or that was cleared.
        GhosttyPointCoordinate end;
        if (e->output_end.set && !ghostty_tracked_grid_ref_point(
            e->output_end.point, GHOSTTY_POINT_TAG_ACTIVE, &end) && end.y >= y) e->output_end.set = false;
        if (rewritten) e->prompt_rewrites++;
        bool room = same_row || e->prompt_count < e->prompt_capacity || e->prompt_capacity == PROMPT_LIMIT;
        if (room || shell_grow_prompts(e)) {
            // A/P pairs and redraws on the same tracked row update its anchor.
            // A different row can be a new prompt even without C/D events.
            if (!same_row) {
                if (e->prompt_count == PROMPT_LIMIT) {
                    // Reuse the oldest handle as the new tail. Retaining a
                    // full index then needs no allocation on each command.
                    e->prompt_head = (e->prompt_head + 1) % e->prompt_capacity;
                } else {
                    e->prompt_count++;
                }
            }
            PromptAnchor *anchor = shell_prompt(e, e->prompt_count - 1);
            if (e->output_end.set) {
                // A replaced end leaves its handle for the next command.
                GhosttyTrackedGridRef spare = anchor->end;
                anchor->end = e->output_end.point;
                anchor->end_before = e->output_end.before;
                e->output_end = (OutputEnd){.point = spare};
            } else if (!same_row || rewritten) {
                ghostty_tracked_grid_ref_free(anchor->end);
                anchor->end = NULL;
            }
            if (!same_row || rewritten) anchor->id = ++e->prompt_sequence;
            if (shell_track(e, &anchor->point, point)) {
                shell_prompt_clear(anchor);
                e->prompt_count--;
            }
        }
        e->prompt_executed = false;
        e->output_open = false;
        report.kind = 1;
        break;
    case GHOSTTY_SEMANTIC_PROMPT_INPUT_START:
        e->prompt_open = false;
        // A B without A is useful, but B after a right/secondary prompt is
        // not a new primary lifecycle stage.
        if (e->auxiliary_prompt) return;
        report.kind = 2;
        break;
    case GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START:
        // Repeated C markers must not move the start of an existing output.
        // One after a secondary prompt means that Bash ran the rest of a paste.
        // Zsh's vared shows such a prompt too, but no marker follows its input.
        if (!e->output_open) shell_output_track(e, &e->output, point);
        else if (e->auxiliary_prompt) e->output.continued = true;
        e->output_open = true;
        e->output_end.set = false;
        e->prompt_executed = true;
        e->auxiliary_prompt = e->prompt_open = false;
        report.kind = 3;
        report.command = event->command.ptr;
        report.command_len = event->command.len;
        break;
    case GHOSTTY_SEMANTIC_PROMPT_COMMAND_END:
        shell_finish_output(e);
        shell_output_end(e, point);
        e->auxiliary_prompt = false;
        e->prompt_open = false;
        report.kind = 4;
        report.has_exit_code = event->has_exit_code;
        report.exit_code = event->exit_code;
        break;
    default: return;
    }
    e->callback(e->userdata, 5, (const uint8_t *)&report, sizeof(report));
}

static void shell_reset(GhosttyTerminal terminal, void *ud) {
    (void)terminal;
    GmuxEngine *e = ud;
    e->status_reported = false;
    shell_clear(e);
    e->history_reset++;
    e->callback(e->userdata, 6, NULL, 0);
}

bool gmux_engine_cursor_at_prompt(GmuxEngine *e) {
    bool at_prompt = false;
    return shell_primary(e) && !ghostty_terminal_get(e->terminal,
        GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT, &at_prompt) && at_prompt;
}

int gmux_engine_prompt(GmuxEngine *e, bool previous) {
    if (!shell_primary(e) || e->held) return 1;
    shell_prune(e);
    GhosttyTerminalScrollbar scrollbar;
    if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &scrollbar)) return -1;
    // Binary search tracked rows. Ordinary output/pruning/reflow preserves
    // their order, and no retained text is extracted on this path.
    size_t lo = 0, hi = e->prompt_count;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        GhosttyPointCoordinate p;
        bool before = ghostty_tracked_grid_ref_point(shell_prompt(e, mid)->point, GHOSTTY_POINT_TAG_SCREEN, &p) ||
            (previous ? p.y < scrollbar.offset : p.y <= scrollbar.offset);
        if (before) lo = mid + 1; else hi = mid;
    }
    size_t i = previous ? lo : lo + 1;
    while (previous ? i > 0 : i <= e->prompt_count) {
        size_t index = previous ? --i : i++ - 1;
        GhosttyTrackedGridRef anchor = shell_prompt(e, index)->point;
        GhosttyPointCoordinate p;
        if (ghostty_tracked_grid_ref_point(anchor, GHOSTTY_POINT_TAG_SCREEN, &p) ||
            !shell_prompt_valid(anchor)) continue;
        gmux_engine_scroll_to(e, p.y);
        return 0;
    }
    return 1;
}

int gmux_engine_output_anchor(GmuxEngine *e, uint16_t x, uint32_t y) {
    if (!shell_primary(e) || e->held) { shell_output_clear(&e->output_anchor); return 1; }
    GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {x, y}};
    return shell_output_track(e, &e->output_anchor, point);
}

static bool shell_point_before(GhosttyPointCoordinate a, GhosttyPointCoordinate b) {
    return a.y < b.y || (a.y == b.y && a.x < b.x);
}

// Whether a prompt was not erased. Reflow can lose the kind of its row, but not of
// its cells, when wrap flags are left over from earlier text. For example, OSC 133;P
// does not end a wrap onto its row, and clearing the screen does not end a wrap from
// the last row in history.
static bool shell_prompt_shown(GhosttyTrackedGridRef anchor) {
    GhosttyGridRef ref = {0};
    return shell_prompt_valid(anchor) ||
        (!ghostty_tracked_grid_ref_snapshot(anchor, &ref) && !shell_output_cell(&ref));
}

// Move the end of a selection back to the last cell with text, like libghostty.
static GhosttyResult shell_output_trim(GmuxEngine *e, GhosttyPointCoordinate start,
    GhosttyPointCoordinate last, GhosttyPointCoordinate *end) {
    for (;; last = (GhosttyPointCoordinate){UINT16_MAX, last.y - 1}) {
        GhosttyPoint row = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {0, last.y}};
        GhosttyGridRef cell = {0};
        uint16_t cols = 0;
        if (ghostty_terminal_grid_ref(e->terminal, row, &cell) ||
            ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols)) return GHOSTTY_NO_VALUE;
        if (last.x >= cols) last.x = cols - 1;
        for (uint32_t x = last.x + 1u; x--;) {
            cell.x = (uint16_t)x;
            if (!shell_has_text(&cell)) continue;
            *end = (GhosttyPointCoordinate){(uint16_t)x, last.y};
            return GHOSTTY_SUCCESS;
        }
        if (last.y <= start.y) return GHOSTTY_NO_VALUE;
    }
}

// Stop before text that prompt hooks printed after the command at start.
static GhosttyResult shell_output_exclude_hooks(GmuxEngine *e, const GhosttyGridRef *ref,
    GhosttyPointCoordinate start, GhosttyPointCoordinate *end) {
    GhosttyTrackedGridRef point = NULL;
    bool before = false;
    size_t i = shell_prompt_below(e, start.y);
    if (i < e->prompt_count) {
        PromptAnchor *prompt = shell_prompt(e, i);
        if (prompt->end && shell_prompt_shown(prompt->point)) {
            point = prompt->end;
            before = prompt->end_before;
        }
    } else if (e->output_end.set) {
        shell_output_end_check(e);
        point = e->output_end.point;
        before = e->output_end.before;
    }
    GhosttyPointCoordinate last, target;
    if (!point) return GHOSTTY_SUCCESS;
    // When the end was discarded, only text printed after it is left.
    if (ghostty_tracked_grid_ref_point(point, GHOSTTY_POINT_TAG_SCREEN, &last)) return GHOSTTY_NO_VALUE;
    if (before) {
        uint16_t cols = 0;
        if (!last.y || ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_COLS, &cols))
            return GHOSTTY_NO_VALUE;
        last = (GhosttyPointCoordinate){cols - 1, last.y - 1};
    }
    if (shell_point_before(last, start) ||
        ghostty_terminal_point_from_grid_ref(e->terminal, ref, GHOSTTY_POINT_TAG_SCREEN, &target) ||
        target.y > last.y) return GHOSTTY_NO_VALUE;
    if (!shell_point_before(last, *end)) return GHOSTTY_SUCCESS;
    return shell_output_trim(e, start, last, end);
}

// Select the output of the command that contains a cell, in screen coordinates.
static GhosttyResult shell_output_at(GmuxEngine *e, const GhosttyGridRef *ref,
    GhosttyPointCoordinate *start, GhosttyPointCoordinate *end) {
    GhosttySelection selection = {0};
    GhosttyResult result = ghostty_terminal_select_output(e->terminal, ref, &selection);
    if (result) return result;
    // libghostty starts at the first cell with text. Tabs leave blank cells, so
    // include those before it to keep the indentation of the first line.
    while (selection.start.x) {
        GhosttyGridRef previous = selection.start;
        previous.x--;
        if (!shell_output_cell(&previous)) break;
        selection.start = previous;
    }
    if (ghostty_terminal_point_from_grid_ref(e->terminal, &selection.start, GHOSTTY_POINT_TAG_SCREEN, start) ||
        ghostty_terminal_point_from_grid_ref(e->terminal, &selection.end, GHOSTTY_POINT_TAG_SCREEN, end))
        return GHOSTTY_INVALID_VALUE;
    return shell_output_exclude_hooks(e, ref, *start, end);
}

static GhosttyResult shell_output_select(GmuxEngine *e, OutputAnchor *anchor,
    GhosttyPointCoordinate *start, GhosttyPointCoordinate *end) {
    GhosttyGridRef ref = {0};
    if (!shell_output_get(e, anchor, &ref)) return GHOSTTY_NO_VALUE;
    GhosttyPointCoordinate first;
    if (ghostty_terminal_point_from_grid_ref(e->terminal, &ref, GHOSTTY_POINT_TAG_SCREEN, &first))
        return GHOSTTY_INVALID_VALUE;
    if (!anchor->continued) {
        GhosttyResult result = shell_output_at(e, &ref, start, end);
        // A Zsh theme can replace the first prompt of a shell before it is marked.
        // libghostty then takes the text of that prompt for the output. Only the
        // start of the output helps, and no input at a secondary prompt may follow.
        if (result || !shell_point_before(*end, first) || anchor->secondary ||
            anchor == &e->output_anchor) return result;
    }
    // Bash asked for more input after running the first commands of a paste.
    // libghostty stops at that prompt, so select all rows up to the next command.
    *start = first;
    GhosttyPointCoordinate last = {UINT16_MAX, 0};
    size_t i = shell_prompt_below(e, start->y), total = 0;
    if (i < e->prompt_count) {
        if (ghostty_tracked_grid_ref_point(shell_prompt(e, i)->point, GHOSTTY_POINT_TAG_SCREEN, &last))
            return GHOSTTY_NO_VALUE;
        last.x = UINT16_MAX;
    } else if (e->prompt_count && shell_prompt(e, e->prompt_count - 1)->id != anchor->prompt_id) {
        return GHOSTTY_NO_VALUE; // the next prompt is at or above the start
    } else if (ghostty_terminal_get(e->terminal, GHOSTTY_TERMINAL_DATA_TOTAL_ROWS, &total)) {
        return GHOSTTY_INVALID_VALUE;
    } else last.y = (uint32_t)total;
    if (last.y <= start->y) return GHOSTTY_NO_VALUE;
    last.y--;
    GhosttyResult result = shell_output_trim(e, *start, last, end);
    // Start at the first row with text, also like libghostty.
    while (!result && shell_output_trim(e, *start,
        (GhosttyPointCoordinate){UINT16_MAX, start->y}, &last)) *start = (GhosttyPointCoordinate){0, start->y + 1};
    return result ? result : shell_output_exclude_hooks(e, &ref, *start, end);
}

int gmux_engine_select_output(GmuxEngine *e, uint8_t target, uint16_t x, uint32_t y) {
    if (!shell_primary(e) || e->held) return 1;
    GhosttyPointCoordinate start, end;
    GhosttyResult result;
    if (target == 1) {
        GhosttyGridRef ref = {0};
        GhosttyPoint point = {.tag = GHOSTTY_POINT_TAG_SCREEN, .value.coordinate = {x, y}};
        if (ghostty_terminal_grid_ref(e->terminal, point, &ref)) return 1;
        result = shell_output_at(e, &ref, &start, &end);
    } else {
        OutputAnchor *anchor = target == 2 ? &e->output_anchor : &e->completed_output;
        result = shell_output_select(e, anchor, &start, &end);
        // A completed target can still exist on the next prompt when its
        // command printed nothing. Fall back only for the default action.
        if (result == GHOSTTY_NO_VALUE && target == 0 && e->output_open)
            result = shell_output_select(e, &e->output, &start, &end);
    }
    if (result == GHOSTTY_NO_VALUE) return 1;
    if (result) return -1;
    gmux_engine_clear_selection(e);
    return gmux_engine_select(e, start.x, start.y, end.x, end.y, 0);
}
