#include "desktop.h"
#include <gdk/x11/gdkx.h>
#include <X11/Xatom.h>
#include <math.h>
#ifdef HAVE_LAYER_SHELL
#include <gtk4-layer-shell.h>
#endif

static int setting(GKeyFile *f,const char *key,int fallback,int lo,int hi) {
    g_autoptr(GError) error=NULL;
    int n=g_key_file_get_integer(f,"Desktop",key,&error);
    return error||n<lo||n>hi?fallback:n;
}
DesktopConfig desktop_config(const char *path) {
    DesktopConfig out={.width=460,.top=76,.right=88};
    g_autoptr(GKeyFile) f=g_key_file_new();
    g_autoptr(GError) read_error=NULL;
    if(!g_key_file_load_from_file(f,path,G_KEY_FILE_NONE,&read_error)) {
        out.enabled=g_error_matches(read_error,G_FILE_ERROR,G_FILE_ERROR_NOENT);
        return out;
    }
    g_autoptr(GError) enabled_error=NULL;
    out.enabled=g_key_file_get_boolean(f,"Desktop","Enabled",&enabled_error);
    if(g_error_matches(enabled_error,G_KEY_FILE_ERROR,G_KEY_FILE_ERROR_KEY_NOT_FOUND)||
       g_error_matches(enabled_error,G_KEY_FILE_ERROR,G_KEY_FILE_ERROR_GROUP_NOT_FOUND)) out.enabled=TRUE;
    out.show_lunar=g_key_file_get_boolean(f,"Desktop","ShowLunar",NULL);
    out.width=setting(f,"Width",out.width,280,800);
    out.top=setting(f,"Top",out.top,0,256);
    out.right=setting(f,"Right",out.right,0,256);
    g_autoptr(GError) lat_error=NULL, lon_error=NULL;
    out.latitude=g_key_file_get_double(f,"Desktop","Latitude",&lat_error);
    out.longitude=g_key_file_get_double(f,"Desktop","Longitude",&lon_error);
    out.has_sunset=!lat_error&&!lon_error&&isfinite(out.latitude)&&isfinite(out.longitude)&&
        fabs(out.latitude)<=89.9&&fabs(out.longitude)<=180.;
    return out;
}
gboolean set_desktop_enabled(const char *path,gboolean enabled,GError **error) {
    g_autoptr(GKeyFile) f=g_key_file_new();
    g_autoptr(GError) read_error=NULL;
    if(!g_key_file_load_from_file(f,path,G_KEY_FILE_KEEP_COMMENTS,&read_error) &&
       !g_error_matches(read_error,G_FILE_ERROR,G_FILE_ERROR_NOENT)) {
        g_propagate_error(error,g_steal_pointer(&read_error));
        return FALSE;
    }
    g_key_file_set_boolean(f,"Desktop","Enabled",enabled);
    gsize len;
    g_autofree char *content=g_key_file_to_data(f,&len,error);
    return content&&g_file_set_contents_full(path,content,len,
        G_FILE_SET_CONTENTS_CONSISTENT,0600,error);
}
/* GTK4 4.18 deprecates these bridge calls; they remain the GTK4 X11 ABI. */
G_GNUC_BEGIN_IGNORE_DEPRECATIONS
static void no_keyboard_focus(Display *x,Window id) {
    XWMHints *hints=XGetWMHints(x,id);
    if(!hints) hints=XAllocWMHints();
    if(hints) { hints->flags|=InputHint; hints->input=False; XSetWMHints(x,id,hints); XFree(hints); }
}
static void position_x11(GtkWindow *window,const DesktopConfig *config,GdkMonitor *monitor,
                         int width,int height,const GdkRectangle *geo) {
    gtk_widget_realize(GTK_WIDGET(window));
    GdkSurface *surface=gtk_native_get_surface(GTK_NATIVE(window));
    Display *x=gdk_x11_display_get_xdisplay(gdk_surface_get_display(surface));
    Window id=gdk_x11_surface_get_xid(surface);
    Atom type=XInternAtom(x,"_NET_WM_WINDOW_TYPE",False);
    Atom desktop=XInternAtom(x,"_NET_WM_WINDOW_TYPE_DESKTOP",False);
    XChangeProperty(x,id,type,XA_ATOM,32,PropModeReplace,(unsigned char *)&desktop,1);
    gdk_x11_surface_set_user_time(surface,0);
    no_keyboard_focus(x,id);
    int scale=gdk_monitor_get_scale_factor(monitor);
    int px=geo->x+MAX(0,geo->width-width-config->right);
    int py=geo->y+MIN(config->top,MAX(0,geo->height-height));
    XMoveResizeWindow(x,id,px*scale,py*scale,(unsigned)(width*scale),(unsigned)(height*scale));
    XFlush(x);
}
gboolean desktop_prepare(GtkWindow *window,const DesktopConfig *config) {
    GdkDisplay *display=gtk_widget_get_display(GTK_WIDGET(window));
    GListModel *monitors=gdk_display_get_monitors(display);
    g_autoptr(GdkMonitor) monitor=NULL;
    if(GDK_IS_X11_DISPLAY(display)) {
        GdkMonitor *primary=gdk_x11_display_get_primary_monitor(display);
        if(primary) monitor=g_object_ref(primary);
    }
    if(!monitor) monitor=g_list_model_get_item(monitors,0);
    if(!monitor) return FALSE;
    GdkRectangle geo; gdk_monitor_get_geometry(monitor,&geo);
    int width=MIN(config->width,MIN(geo.width,geo.height*1200/680));
    if(width<1) return FALSE;
    int height=(width*680+1199)/1200;
    gtk_window_set_default_size(window,width,height);
    gtk_window_set_decorated(window,FALSE);
    gtk_window_set_resizable(window,FALSE);
    gtk_widget_set_can_focus(GTK_WIDGET(window),FALSE);
    if(GDK_IS_X11_DISPLAY(display)) {
        position_x11(window,config,monitor,width,height,&geo);
        return TRUE;
    }
#ifdef HAVE_LAYER_SHELL
    if(gtk_layer_is_supported()) {
        gtk_layer_init_for_window(window);
        gtk_layer_set_namespace(window,"jwm-desktop-clock");
        gtk_layer_set_layer(window,GTK_LAYER_SHELL_LAYER_BOTTOM);
        gtk_layer_set_keyboard_mode(window,GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
        gtk_layer_set_exclusive_zone(window,0);
        gtk_layer_set_monitor(window,monitor);
        gtk_layer_set_anchor(window,GTK_LAYER_SHELL_EDGE_TOP,TRUE);
        gtk_layer_set_anchor(window,GTK_LAYER_SHELL_EDGE_RIGHT,TRUE);
        gtk_layer_set_margin(window,GTK_LAYER_SHELL_EDGE_TOP,MIN(config->top,MAX(0,geo.height-height)));
        gtk_layer_set_margin(window,GTK_LAYER_SHELL_EDGE_RIGHT,MIN(config->right,MAX(0,geo.width-width)));
        return TRUE;
    }
#endif
    return FALSE;
}

void desktop_present(GtkWindow *window) {
    /* Unlike gtk_window_present(), mapping does not request activation. */
    gtk_widget_set_visible(GTK_WIDGET(window),TRUE);
    GdkSurface *surface=gtk_native_get_surface(GTK_NATIVE(window));
    if(GDK_IS_X11_SURFACE(surface)) {
        /* GTK X11 rebuilds WM_HINTS synchronously when mapping. Preserve its
         * group leader and other fields, then restore the desktop input bit. */
        Display *x=gdk_x11_display_get_xdisplay(gdk_surface_get_display(surface));
        no_keyboard_focus(x,gdk_x11_surface_get_xid(surface));
        XFlush(x);
    }
}
G_GNUC_END_IGNORE_DEPRECATIONS
