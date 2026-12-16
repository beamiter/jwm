#include "desktop.h"
#include <gdk/x11/gdkx.h>
#include <X11/Xatom.h>
#include <X11/extensions/Xrandr.h>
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
    DesktopConfig out={.width=460,.top=76,.right=88,.plan=DEFAULT_PLAN};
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
    g_autofree char *background=g_key_file_get_string(f,"Desktop","Background",NULL);
    out.glass=g_strcmp0(background,"liquid-glass")==0;
    out.width=setting(f,"Width",out.width,280,800);
    out.top=setting(f,"Top",out.top,0,256);
    out.right=setting(f,"Right",out.right,0,256);
    g_autoptr(GError) lat_error=NULL, lon_error=NULL;
    Location *place=&out.plan.place;
    place->lat=g_key_file_get_double(f,"Desktop","Latitude",&lat_error);
    place->lon=g_key_file_get_double(f,"Desktop","Longitude",&lon_error);
    place->set=!lat_error&&!lon_error&&location_valid(place->lat,place->lon);
    Countdown *t=&out.plan.timer;
    t->seconds=setting(f,"TimerSeconds",t->seconds,1,TIMER_MAX);
    Alarm *alarm=&out.plan.alarm;
    alarm->minute=setting(f,"AlarmMinute",alarm->minute,0,1439);
    alarm->repeat=setting(f,"AlarmRepeat",ONCE,0,REPEAT_COUNT-1);
    if(!out.enabled) return out;

    /* Only translate back to a monotonic deadline when the widget starts.
     * An unrelated preferences edit must never restart a countdown. */
    gint64 wall=g_get_real_time(),limit=t->seconds*G_TIME_SPAN_SECOND;
    gint64 until=g_key_file_get_int64(f,"Desktop","TimerEndUs",NULL);
    gint64 paused=g_key_file_get_int64(f,"Desktop","TimerPausedUs",NULL);
    if(until>=wall-5*G_TIME_SPAN_MINUTE && until<=wall+limit)
        t->end=MAX(1,g_get_monotonic_time()+until-wall);
    else if(paused>0 && paused<=limit) t->paused=paused;
    gint64 due=g_key_file_get_int64(f,"Desktop","AlarmDue",NULL);
    if(due>0 && due<=wall/G_TIME_SPAN_SECOND+8*86400) {
        if(due>=wall/G_TIME_SPAN_SECOND-300) {
            alarm->due=due;
            alarm->snoozed=g_key_file_get_boolean(f,"Desktop","Snoozed",NULL);
        } else if(alarm->repeat!=ONCE) {
            g_autoptr(GDateTime) now=g_date_time_new_now_local();
            alarm->due=next_alarm(now,alarm->minute,alarm->repeat);
        }
    }
    return out;
}

static GKeyFile *open_settings(const char *path,GError **error) {
    g_autoptr(GKeyFile) f=g_key_file_new();
    g_autoptr(GError) read_error=NULL;
    if(!g_key_file_load_from_file(f,path,G_KEY_FILE_KEEP_COMMENTS,&read_error) &&
       !g_error_matches(read_error,G_FILE_ERROR,G_FILE_ERROR_NOENT)) {
        g_propagate_error(error,g_steal_pointer(&read_error));
        return NULL;
    }
    return g_steal_pointer(&f);
}
static gboolean write_settings(GKeyFile *f,const char *path,GError **error) {
    gsize len;
    g_autofree char *content=g_key_file_to_data(f,&len,error);
    return content&&g_file_set_contents_full(path,content,len,
        G_FILE_SET_CONTENTS_CONSISTENT,0600,error);
}
static void deadline(GKeyFile *f,const char *name,gint64 value) {
    if(value>0) g_key_file_set_int64(f,"Desktop",name,value);
    else g_key_file_remove_key(f,"Desktop",name,NULL);
}
gboolean save_plan(const char *path,const ClockPlan *plan,PlanChange change,GError **error) {
    g_autoptr(GKeyFile) f=open_settings(path,error);
    if(!f) return FALSE;
    if(change&SAVE_LOCATION) {
        if(plan->place.set) {
            g_key_file_set_double(f,"Desktop","Latitude",plan->place.lat);
            g_key_file_set_double(f,"Desktop","Longitude",plan->place.lon);
        } else {
            g_key_file_remove_key(f,"Desktop","Latitude",NULL);
            g_key_file_remove_key(f,"Desktop","Longitude",NULL);
        }
    }
    if(change&SAVE_TIMER) {
        Countdown timer=plan->timer;
        g_key_file_set_integer(f,"Desktop","TimerSeconds",timer.seconds);
        gint64 end=timer.end?g_get_real_time()+remaining_us(timer,g_get_monotonic_time()):0;
        deadline(f,"TimerEndUs",end);
        deadline(f,"TimerPausedUs",timer.paused);
    }
    if(change&SAVE_ALARM) {
        Alarm a=plan->alarm;
        g_key_file_set_integer(f,"Desktop","AlarmMinute",a.minute);
        g_key_file_set_integer(f,"Desktop","AlarmRepeat",a.repeat);
        deadline(f,"AlarmDue",a.due);
        g_key_file_set_boolean(f,"Desktop","Snoozed",a.snoozed);
    }
    return write_settings(f,path,error);
}
gboolean set_desktop_setting(const char *path,const char *key,const char *value,GError **error) {
    g_autoptr(GKeyFile) f=open_settings(path,error);
    if(!f) return FALSE;
    g_key_file_set_string(f,"Desktop",key,value);
    if(!strcmp(key,"Enabled")&&!strcmp(value,"false")) {
        deadline(f,"TimerPausedUs",0);
        deadline(f,"TimerEndUs",0);
        deadline(f,"AlarmDue",0);
        g_key_file_remove_key(f,"Desktop","Snoozed",NULL);
    }
    return write_settings(f,path,error);
}
/* GTK4 4.18 deprecates these bridge calls; they remain the GTK4 X11 ABI. */
G_GNUC_BEGIN_IGNORE_DEPRECATIONS
static void free_output(gpointer data) {
    DesktopOutput *output=data;
    g_clear_object(&output->monitor);
    g_free(output);
}

static void add_output(GPtrArray *outputs,GdkRectangle geo,int scale,Atom id,GdkMonitor *monitor) {
    if(geo.width<1||geo.height<1) return;
    /* Cloned X11 outputs share one desktop rectangle. Wayland layer surfaces
     * must be bound to their own wl_output even if both origins are (0,0). */
    for(guint i=0;id && i<outputs->len;i++) {
        DesktopOutput *other=outputs->pdata[i];
        if(gdk_rectangle_equal(&geo,&other->geometry)) return;
    }
    DesktopOutput *out=g_new0(DesktopOutput,1);
    out->geometry=geo;
    out->scale=scale;
    out->randr_id=id;
    if(monitor) out->monitor=g_object_ref(monitor);
    g_ptr_array_add(outputs,out);
}

GPtrArray *desktop_outputs(GdkDisplay *display) {
    GPtrArray *outputs=g_ptr_array_new_with_free_func(free_output);
    GListModel *monitors=gdk_display_get_monitors(display);
    if(GDK_IS_X11_DISPLAY(display)) {
        /* Match JWM's RandR 1.5 enumeration. GTK omits logical monitors
         * with no directly attached connector, such as a split ultrawide. */
        Display *x=gdk_x11_display_get_xdisplay(display);
        int major,minor;
        if(XRRQueryVersion(x,&major,&minor)&&(major>1||(major==1&&minor>=5))) {
            int count=0;
            XRRMonitorInfo *info=XRRGetMonitors(x,gdk_x11_display_get_xrootwindow(display),True,&count);
            g_autoptr(GdkMonitor) first=g_list_model_get_item(monitors,0);
            int scale=first?gdk_monitor_get_scale_factor(first):1;
            for(int i=0;info && i<count;i++) {
                XRRMonitorInfo *m=&info[i];
                GdkRectangle geo={m->x/scale,m->y/scale,m->width/scale,m->height/scale};
                add_output(outputs,geo,scale,m->name,NULL);
            }
            if(info) XRRFreeMonitors(info);
            if(outputs->len) return outputs;
        }
    }
    for(guint i=0;i<g_list_model_get_n_items(monitors);i++) {
        g_autoptr(GdkMonitor) m=g_list_model_get_item(monitors,i);
        if(!m||!gdk_monitor_is_valid(m)) continue;
        GdkRectangle geo;
        gdk_monitor_get_geometry(m,&geo);
        add_output(outputs,geo,gdk_monitor_get_scale_factor(m),None,m);
    }
    return outputs;
}

/* Place a newly opened X11 panel by the clock. Subsequent movement belongs
 * to the user. Other backends position the ordinary settings window. */
void position_editor(GtkWindow *editor,GtkWindow *owner,const DesktopOutput *output) {
    GdkSurface *anchor=gtk_native_get_surface(GTK_NATIVE(owner));
    if(!anchor||!GDK_IS_X11_SURFACE(anchor)) return;
    GdkDisplay *display=gdk_surface_get_display(anchor);
    GdkRectangle geo=output->geometry;
    int scale=output->scale;
    Display *x=gdk_x11_display_get_xdisplay(display);
    int ax,ay,w,h;
    Window child;
    if(!XTranslateCoordinates(x,gdk_x11_surface_get_xid(anchor),
        gdk_x11_display_get_xrootwindow(display),0,0,&ax,&ay,&child)) return;
    GtkWidget *widget=GTK_WIDGET(editor);
    gtk_widget_realize(widget);
    gtk_widget_measure(widget,GTK_ORIENTATION_HORIZONTAL,-1,NULL,&w,NULL,NULL);
    gtk_widget_measure(widget,GTK_ORIENTATION_VERTICAL,w,NULL,&h,NULL,NULL);
    int left=ax/scale+(gdk_surface_get_width(anchor)-w)/2;
    int top=ay/scale+gdk_surface_get_height(anchor)+12;
    if(top+h>geo.y+geo.height && ay/scale-h-12>=geo.y) top=ay/scale-h-12;
    left=CLAMP(left,geo.x,geo.x+MAX(0,geo.width-w));
    top=CLAMP(top,geo.y,geo.y+MAX(0,geo.height-h));
    GdkSurface *surface=gtk_native_get_surface(GTK_NATIVE(editor));
    XMoveWindow(x,gdk_x11_surface_get_xid(surface),left*scale,top*scale);
}

static void no_keyboard_focus(Display *x,Window id) {
    XWMHints *hints=XGetWMHints(x,id);
    if(!hints) hints=XAllocWMHints();
    if(hints) { hints->flags|=InputHint; hints->input=False; XSetWMHints(x,id,hints); XFree(hints); }
}
static void position_x11(GtkWindow *window,const DesktopConfig *config,int scale,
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
    int px=geo->x+MAX(0,geo->width-width-config->right);
    int py=geo->y+MIN(config->top,MAX(0,geo->height-height));
    XMoveResizeWindow(x,id,px*scale,py*scale,(unsigned)(width*scale),(unsigned)(height*scale));
    XFlush(x);
}
gboolean desktop_prepare(GtkWindow *window,const DesktopConfig *config,const DesktopOutput *output) {
    GdkDisplay *display=gtk_widget_get_display(GTK_WIDGET(window));
    GdkRectangle geo=output->geometry;
    int width=MIN(config->width,MIN(geo.width,geo.height*1200/680));
    if(width<1) return FALSE;
    int height=(width*680+1199)/1200;
    gtk_window_set_default_size(window,width,height);
    gtk_window_set_decorated(window,FALSE);
    gtk_window_set_resizable(window,FALSE);
    gtk_widget_set_can_focus(GTK_WIDGET(window),FALSE);
    if(GDK_IS_X11_DISPLAY(display)) {
        position_x11(window,config,output->scale,width,height,&geo);
        return TRUE;
    }
#ifdef HAVE_LAYER_SHELL
    if(gtk_layer_is_supported()) {
        gtk_layer_init_for_window(window);
        gtk_layer_set_namespace(window,"jwm-desktop-clock");
        gtk_layer_set_layer(window,GTK_LAYER_SHELL_LAYER_BOTTOM);
        gtk_layer_set_keyboard_mode(window,GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
        gtk_layer_set_exclusive_zone(window,0);
        gtk_layer_set_monitor(window,output->monitor);
        gtk_layer_set_anchor(window,GTK_LAYER_SHELL_EDGE_TOP,TRUE);
        gtk_layer_set_anchor(window,GTK_LAYER_SHELL_EDGE_RIGHT,TRUE);
        gtk_layer_set_margin(window,GTK_LAYER_SHELL_EDGE_TOP,MIN(config->top,MAX(0,geo.height-height)));
        gtk_layer_set_margin(window,GTK_LAYER_SHELL_EDGE_RIGHT,MIN(config->right,MAX(0,geo.width-width)));
        return TRUE;
    }
#endif
    return FALSE;
}

/* Both X11 transports update per-window effects on WM_CLASS changes.
 * Keep the instance stable and switch the backdrop without remapping. */
void desktop_background(GtkWindow *window,gboolean glass) {
    GdkSurface *surface=gtk_native_get_surface(GTK_NATIVE(window));
    if(!surface||!GDK_IS_X11_SURFACE(surface)) return;
    Display *x=gdk_x11_display_get_xdisplay(gdk_surface_get_display(surface));
    XClassHint hint={.res_name="jwm-desktop-clock",
        .res_class=glass?"jwm-desktop-clock-glass":"jwm-desktop-clock-transparent"};
    XSetClassHint(x,gdk_x11_surface_get_xid(surface),&hint);
    XFlush(x);
}
void desktop_present(GtkWindow *window) {
    /* Unlike gtk_window_present(), mapping does not request activation. */
    gtk_widget_set_visible(GTK_WIDGET(window),TRUE);
    GdkSurface *surface=gtk_native_get_surface(GTK_NATIVE(window));
    if(surface && GDK_IS_X11_SURFACE(surface)) {
        /* GTK rewrites WM_HINTS and _NET_WM_STATE when mapping. Request
         * Below afterwards so the widget also stays behind unfocused tiles. */
        GdkDisplay *display=gdk_surface_get_display(surface);
        Display *x=gdk_x11_display_get_xdisplay(display);
        Window id=gdk_x11_surface_get_xid(surface);
        no_keyboard_focus(x,id);
        XEvent event={.xclient={
            .type=ClientMessage,.window=id,.format=32,
            .message_type=XInternAtom(x,"_NET_WM_STATE",False),
            /* EWMH: add, first atom, second atom, application source. */
            .data.l={1,(long)XInternAtom(x,"_NET_WM_STATE_BELOW",False),0,1,0}
        }};
        XSendEvent(x,gdk_x11_display_get_xrootwindow(display),False,
                   SubstructureRedirectMask|SubstructureNotifyMask,&event);
        XFlush(x);
    }
}
G_GNUC_END_IGNORE_DEPRECATIONS
