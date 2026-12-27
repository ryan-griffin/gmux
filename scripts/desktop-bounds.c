// Preloaded into Gmux by desktop.py to correct the positions GTK reports to
// accessibility tools. GTK adds up each widget's position relative to its parent,
// but leaves out the parents' padding and borders, so nested widgets are off.
// This gives positions in the window directly, as AT-SPI's parent coordinates,
// which GTK passes through unchanged. A negative width marks a widget that a click
// at its center would not reach.
#include <gtk/gtk.h>

static gboolean window_bounds(GtkWidget *widget, graphene_rect_t *bounds) {
    GtkNative *native = gtk_widget_get_native(widget);
    if (!native || !gtk_widget_compute_bounds(widget, GTK_WIDGET(native), bounds)) return FALSE;
    // Popovers and tooltips have their own surfaces, positioned relative to their parent's.
    while (!GTK_IS_WINDOW(native)) {
        GdkSurface *surface = gtk_native_get_surface(native);
        GtkWidget *parent = gtk_widget_get_parent(GTK_WIDGET(native));
        GtkNative *parent_native = parent ? gtk_widget_get_native(parent) : NULL;
        if (!GDK_IS_POPUP(surface) || !parent_native) return FALSE;
        double x, y, parent_x, parent_y;
        gtk_native_get_surface_transform(native, &x, &y);
        gtk_native_get_surface_transform(parent_native, &parent_x, &parent_y);
        graphene_rect_offset(bounds, x - parent_x + gdk_popup_get_position_x(GDK_POPUP(surface)),
                             y - parent_y + gdk_popup_get_position_y(GDK_POPUP(surface)));
        native = parent_native;
    }
    return TRUE;
}

static gboolean contains(GtkWidget *widget, GtkWidget *picked) {
    return picked && (picked == widget || gtk_widget_is_ancestor(picked, widget));
}

// Find an open popover that takes every click outside it, and so any on the widget.
static gboolean popover_blocks(GtkWidget *parent, GtkWidget *widget) {
    if (GTK_IS_POPOVER(parent) && gtk_widget_get_mapped(parent) &&
        gtk_popover_get_autohide(GTK_POPOVER(parent)) && !contains(parent, widget))
        return TRUE;
    for (GtkWidget *child = gtk_widget_get_first_child(parent); child; child = gtk_widget_get_next_sibling(child))
        if (popover_blocks(child, widget)) return TRUE;
    return FALSE;
}

static gboolean clickable(GtkWidget *widget) {
    GtkWidget *native = GTK_WIDGET(gtk_widget_get_native(widget));
    graphene_rect_t bounds;
    // A tooltip closes when the pointer moves to it.
    if (!(GTK_IS_WINDOW(native) || GTK_IS_POPOVER(native)) || !gtk_widget_compute_bounds(widget, native, &bounds))
        return FALSE;
    double x = bounds.origin.x + bounds.size.width / 2, y = bounds.origin.y + bounds.size.height / 2;
    // The second pick finds widgets that leave clicks to whatever is behind them, such as some labels.
    return (contains(widget, gtk_widget_pick(native, x, y, GTK_PICK_INSENSITIVE)) ||
            contains(widget, gtk_widget_pick(native, x, y, GTK_PICK_INSENSITIVE | GTK_PICK_NON_TARGETABLE))) &&
           !popover_blocks(GTK_WIDGET(gtk_widget_get_root(widget)), widget);
}

static gboolean get_bounds(GtkAccessible *self, int *x, int *y, int *width, int *height) {
    if (!gtk_widget_get_realized(GTK_WIDGET(self))) return FALSE;
    graphene_rect_t bounds = GRAPHENE_RECT_INIT_ZERO;
    window_bounds(GTK_WIDGET(self), &bounds);
    *x = (int)roundf(bounds.origin.x);
    *y = (int)roundf(bounds.origin.y);
    *width = (int)roundf(bounds.size.width);
    *height = (int)roundf(bounds.size.height);
    if (!clickable(GTK_WIDGET(self))) *width = -*width;
    return TRUE;
}

__attribute__((constructor)) static void install(void) {
    // Gmux's own children, such as its daemon and shells, must not load this.
    g_unsetenv("LD_PRELOAD");
    // Widget classes created after this inherit the replacement.
    GTypeClass *widget = g_type_class_ref(GTK_TYPE_WIDGET);
    GtkAccessibleInterface *interface = g_type_interface_peek(widget, GTK_TYPE_ACCESSIBLE);
    interface->get_bounds = get_bounds;
}
