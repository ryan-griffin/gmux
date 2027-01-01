// An input method for tests, which treats keys as IBus and its Hangul engine do.
//
// A letter is composed until the next one commits it. Backspace turns z into y and removes any
// other. Any other key commits it. Then, if it has a character, the input method commits that
// too, and otherwise leaves the key to the application. Three keys cause what otherwise depends on timing:
//   !  drops the composed text once the key is handled, as when IBus resets its engine
//   @  drops it while the next key is handled
//   ~  lets the next key run other events for a while, as when IBus replies late
#include <gtk/gtk.h>
#include <gtk/gtkimmodule.h>

typedef struct {
    GtkIMContext parent;
    char text[2];
    guint drop;
    gboolean slow;
    gboolean drop_next;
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

static gboolean drop(gpointer data) {
    TestContext *self = data;
    self->drop = 0;
    show(self, 0);
    return G_SOURCE_REMOVE;
}

static gboolean filter_keypress(GtkIMContext *context, GdkEvent *event) {
    TestContext *self = (TestContext *)context;
    guint key = gdk_key_event_get_keyval(event);
    if (gdk_event_get_event_type(event) != GDK_KEY_PRESS || gdk_key_event_is_modifier(event))
        return FALSE;
    g_object_ref(self);
    gboolean used = TRUE;
    if (key == '!') {
        if (!self->drop)
            self->drop = g_idle_add_full(G_PRIORITY_HIGH, drop, self, NULL); // Before later keys
    } else if (key == '@') {
        self->drop_next = TRUE;
    } else if (key == '~') {
        self->slow = TRUE;
    } else {
        if (self->slow) {
            self->slow = FALSE;
            gint64 end = g_get_monotonic_time() + G_USEC_PER_SEC;
            while (g_get_monotonic_time() < end)
                if (!g_main_context_iteration(NULL, FALSE))
                    g_usleep(1000);
        }
        if (self->drop_next) {
            self->drop_next = FALSE;
            show(self, 0);
        }
        if (key == GDK_KEY_BackSpace && self->text[0]) {
            show(self, self->text[0] == 'z' ? 'y' : 0);
        } else {
            commit(self);
            used = key >= ' ' && key <= '~';
            if (key >= 'a' && key <= 'z')
                show(self, key);
            else if (used)
                g_signal_emit_by_name(self, "commit", (char[]){key, 0});
        }
    }
    g_object_unref(self);
    return used;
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

static void reset(GtkIMContext *context) {
    commit((TestContext *)context);
}

static void finalize(GObject *object) {
    TestContext *self = (TestContext *)object;
    g_clear_handle_id(&self->drop, g_source_remove);
    G_OBJECT_CLASS(test_context_parent_class)->finalize(object);
}

static void test_context_class_init(TestContextClass *class) {
    G_OBJECT_CLASS(class)->finalize = finalize;
    class->filter_keypress = filter_keypress;
    class->get_preedit_string = get_preedit_string;
    class->reset = reset;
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
