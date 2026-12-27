// Preloaded into Mutter by wayland_test_support.py so that a click has the modifiers
// held with it. Mutter 50 and 51 take key events from an input thread, and modifiers
// from a copy that the thread updates separately. When busy with earlier input, Mutter
// can handle a modifier's key event while that copy is out of date. It then tells
// clients about the modifier only at the next key event, however late that is. Give it
// the modifiers of the main thread's own keyboard state, which each key event updates.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <sys/types.h>
#include <unistd.h>

// Mutter has libxkbcommon loaded, so its headers need not be installed.
struct xkb_state;
struct xkb_state *xkb_state_ref(struct xkb_state *state);
void xkb_state_unref(struct xkb_state *state);
unsigned xkb_state_serialize_mods(struct xkb_state *state, int components);
enum { DEPRESSED = 1, LATCHED = 2, LOCKED = 4 };

static struct xkb_state *client_keyboard;

int xkb_state_update_key(struct xkb_state *state, unsigned key, int direction) {
    int (*update)(struct xkb_state *, unsigned, int) = dlsym(RTLD_NEXT, "xkb_state_update_key");
    // The input thread has a keyboard state of its own.
    if (gettid() == getpid() && state != client_keyboard) {
        xkb_state_unref(client_keyboard);
        client_keyboard = xkb_state_ref(state);
    }
    return update(state, key, direction);
}

void clutter_keymap_get_modifier_state(void *keymap, unsigned *pressed, unsigned *latched,
                                       unsigned *locked) {
    if (!client_keyboard) {
        void (*get)(void *, unsigned *, unsigned *, unsigned *) =
            dlsym(RTLD_NEXT, "clutter_keymap_get_modifier_state");
        get(keymap, pressed, latched, locked);
        return;
    }
    *pressed = xkb_state_serialize_mods(client_keyboard, DEPRESSED);
    *latched = xkb_state_serialize_mods(client_keyboard, LATCHED);
    *locked = xkb_state_serialize_mods(client_keyboard, LOCKED);
}
