// Preloaded into Gmux by remotes-ui-smoke-test.py to count widgets that have not been
// freed. Unlike resident memory, the count does not depend on renderer caches or malloc.
// It is kept as text in the file that GMUX_TEST_LIVE_WIDGETS names.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <gtk/gtk.h>
#include <unistd.h>

static int live;

// GTK creates and frees widgets on the main thread only.
static void record(int change) {
    static int file = -1;
    if (file < 0) file = open(g_getenv("GMUX_TEST_LIVE_WIDGETS"), O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
    char text[16];
    live += change;
    int length = g_snprintf(text, sizeof text, "%10d\n", live);
    if (pwrite(file, text, length, 0) != length) g_error("Could not record the live widgets");
}

static void freed(gpointer data) {
    (void)data;
    record(-1);
}

static gpointer created(gpointer object) {
    // The data goes away when the widget is finalized. Disposing it is not enough.
    GQuark counted = g_quark_from_static_string("gmux-test-live-widget");
    if (GTK_IS_WIDGET(object) && !g_object_get_qdata(object, counted)) {
        g_object_set_qdata_full(object, counted, GINT_TO_POINTER(1), freed);
        record(1);
    }
    return object;
}

GObject *g_object_new_with_properties(GType type, guint count, const char *names[], const GValue values[]) {
    static GObject *(*create)(GType, guint, const char *[], const GValue[]);
    if (!create) create = dlsym(RTLD_NEXT, "g_object_new_with_properties");
    return created(create(type, count, names, values));
}

GObject *g_object_new_valist(GType type, const char *first, va_list arguments) {
    static GObject *(*create)(GType, const char *, va_list);
    if (!create) create = dlsym(RTLD_NEXT, "g_object_new_valist");
    return created(create(type, first, arguments));
}

gpointer g_object_new(GType type, const char *first, ...) {
    va_list arguments;
    va_start(arguments, first);
    GObject *object = g_object_new_valist(type, first, arguments);
    va_end(arguments);
    return object;
}
