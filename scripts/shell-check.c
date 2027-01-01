// Count the native references behind shell prompts, which no production API reports.
#define _POSIX_C_SOURCE 200809L
#include <ghostty/vt.h>

static size_t refs, peak_refs, render_updates;
static GhosttyResult count_track(GhosttyTerminal terminal, GhosttyPoint point, GhosttyTrackedGridRef *out) {
    GhosttyResult result = ghostty_terminal_grid_ref_track(terminal, point, out);
    if (!result && ++refs > peak_refs) peak_refs = refs;
    return result;
}
static void count_free(GhosttyTrackedGridRef ref) {
    if (ref) refs--;
    ghostty_tracked_grid_ref_free(ref);
}
static GhosttyResult count_update(GhosttyRenderState state, GhosttyTerminal terminal) {
    render_updates++;
    return ghostty_render_state_update(state, terminal);
}
#define ghostty_terminal_grid_ref_track count_track
#define ghostty_tracked_grid_ref_free count_free
#define ghostty_render_state_update count_update
#include "../src/ghostty_bridge.c"
#include <assert.h>
#include <stdio.h>

static void event(void *ud, int kind, const uint8_t *data, size_t len) {
    (void)ud; (void)kind; (void)data; (void)len;
}
static void write_text(GmuxEngine *e, const char *text) {
    gmux_engine_write(e, (const uint8_t *)text, strlen(text));
}
static size_t prompts(GmuxEngine *e) {
    GmuxMemoryUsage memory = {0};
    assert(!gmux_engine_memory_usage(e, &memory));
    return memory.prompt_anchors;
}
static void check(bool hook) {
    refs = peak_refs = render_updates = 0;
    GmuxViewBudget *budget = gmux_engine_view_budget_new(128 * 1024 * 1024, 10000);
    GmuxEngine *e = gmux_engine_new(NULL, event);
    assert(e && !gmux_engine_resize(e, 80, 24, 0, 0, 0, 0));
    GmuxRetentionLimits limits = {.max_bytes = {.unlimited = true}, .max_lines = {.unlimited = true}};
    assert(!gmux_engine_retention(e, &limits));
    GmuxView *hidden[4];
    for (size_t i = 0; i < 4; i++) {
        hidden[i] = gmux_engine_view_new(e, budget);
        assert(hidden[i]);
        gmux_engine_view_set_active(hidden[i], false);
    }
    // Enough commands to replace every entry of the prompt index.
    for (size_t i = 0; i < 2 * PROMPT_LIMIT + 1; i++) {
        write_text(e, "\x1b]133;A\x07$ \x1b]133;B\x07" "command\r\n\x1b]133;C\x07result\r\n\x1b]133;D;0\x07");
        if (hook) write_text(e, "hook\r\n");
    }
    assert(prompts(e) == PROMPT_LIMIT);
    // Two output targets with two references each, and the end of the latest output.
    // Text from a prompt hook gives each prompt a second reference.
    size_t limit = PROMPT_LIMIT * (hook ? 2 : 1) + 5;
    assert(refs > PROMPT_LIMIT * (hook ? 2 : 1) - 2 && peak_refs <= limit);
    assert(!render_updates);
    write_text(e, "\x1b[2J\x1b[3J");
    size_t pruned = refs;
    assert(pruned < PROMPT_LIMIT / 2);
    for (size_t i = 0; i < 4; i++) gmux_engine_view_free(hidden[i]);
    gmux_engine_free(e);
    gmux_engine_view_budget_free(budget);
    assert(!refs);
    printf("hook=%d peak=%zu pruned=%zu\n", hook, peak_refs, pruned);
}
int main(void) {
    check(false);
    check(true);
    puts("PASS: prompt references stay bounded, release on prune and teardown, and do not render hidden views");
}
