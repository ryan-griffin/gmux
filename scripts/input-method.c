// An input method for tests, which treats keys as IBus and its Hangul engine do.
//
// A letter is composed until the next key commits it. If that key has a character, the input
// method composes or commits that too, and otherwise leaves the key to the application. A q
// becomes Q, except at a password prompt, where the input method leaves it alone. It logs the
// cursor positions that it is given.
#include <gtk/gtk.h>
#include <gtk/gtkimmodule.h>

typedef struct {
    GtkIMContext parent;
    char text[2];
} TestContext;
typedef GtkIMContextClass TestContextClass;

G_DEFINE_DYNAMIC_TYPE(TestContext, test_context, GTK_TYPE_IM_CONTEXT)

static void show(TestContext *self, char text) {
    gboolean shown = self->text[0];
    self->text[0] = text;
    if (!shown && text)
        g_signal_emit_by_name(self, "preedit-start");
    if (shown || text)
        g_signal_emit_by_name(self, "preedit-changed");
    if (shown && !text)
        g_signal_emit_by_name(self, "preedit-end");
}

static void commit(TestContext *self) {
    char text[2] = {self->text[0]};
    show(self, 0);
    if (text[0])
        g_signal_emit_by_name(self, "commit", text);
}

static gboolean filter_keypress(GtkIMContext *context, GdkEvent *event) {
    TestContext *self = (TestContext *)context;
    guint key = gdk_key_event_get_keyval(event);
    if (gdk_event_get_event_type(event) != GDK_KEY_PRESS || gdk_key_event_is_modifier(event))
        return FALSE;
    GtkInputPurpose purpose;
    g_object_get(self, "input-purpose", &purpose, NULL);
    gboolean letter = key >= 'a' && key <= 'z' && !(key == 'q' && purpose == GTK_INPUT_PURPOSE_PASSWORD);
    if (letter && self->text[0]) {
        // The composed text changes without being empty in between.
        char text[2] = {self->text[0]};
        g_signal_emit_by_name(self, "commit", text);
    } else {
        commit(self);
    }
    if (letter)
        show(self, key == 'q' ? 'Q' : key);
    else if (key >= ' ' && key <= '~' && key != 'q')
        g_signal_emit_by_name(self, "commit", (char[]){key, 0});
    else
        return FALSE;
    return TRUE;
}

static void get_preedit_string(GtkIMContext *context, char **text, PangoAttrList **attributes, int *cursor) {
    TestContext *self = (TestContext *)context;
    if (text)
        *text = g_strdup(self->text);
    if (attributes)
        *attributes = pango_attr_list_new();
    if (cursor)
        *cursor = self->text[0] ? 1 : 0;
}

static void set_cursor_location(GtkIMContext *context, GdkRectangle *area) {
    (void)context;
    g_printerr("Cursor at %d %d\n", area->x, area->y);
}

static void reset(GtkIMContext *context) {
    commit((TestContext *)context);
}

static void test_context_class_init(TestContextClass *class) {
    class->filter_keypress = filter_keypress;
    class->get_preedit_string = get_preedit_string;
    class->reset = reset;
    class->set_cursor_location = set_cursor_location;
}

static void test_context_class_finalize(TestContextClass *class) {
    (void)class;
}

static void test_context_init(TestContext *self) {
    (void)self;
}

G_MODULE_EXPORT void g_io_module_load(GIOModule *module) {
    g_type_module_use(G_TYPE_MODULE(module));
    test_context_register_type(G_TYPE_MODULE(module));
    g_io_extension_point_implement(GTK_IM_MODULE_EXTENSION_POINT_NAME, test_context_get_type(), "gmux-test", 0);
}

G_MODULE_EXPORT void g_io_module_unload(GIOModule *module) {
    (void)module;
}

G_MODULE_EXPORT char **g_io_module_query(void) {
    char *points[] = {GTK_IM_MODULE_EXTENSION_POINT_NAME, NULL};
    return g_strdupv(points);
}
