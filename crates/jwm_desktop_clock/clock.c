#include <gtk/gtk.h>
#include <pango/pangocairo.h>
#include <unicode/ucal.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include <glib/gstdio.h>
#include "desktop.h"

#define W 1200.
#define H 680.
typedef struct {
    GtkApplication *app;
    GtkWidget *canvas;
    GtkWindow *window;
    GFileMonitor *config_monitor;
    char *config_file;
    gboolean desktop, desktop_failed, show_lunar;

    gboolean armed, daylight_configured, fullscreen;
    int alarm_minute, timer_minutes;
    guint tick_id;
    double lat, lon;
    gint64 timer_until, alarm_until;
    char notice[80];
} Clock;

static const char *week[]={"一","二","三","四","五","六","日"};
static const char *stems[]={"甲","乙","丙","丁","戊","己","庚","辛","壬","癸"};
static const char *branches[]={"子","丑","寅","卯","辰","巳","午","未","申","酉","戌","亥"};
static const char *months[]={"正","二","三","四","五","六","七","八","九","十","冬","腊"};
static const char *days[]={"初一","初二","初三","初四","初五","初六","初七","初八","初九","初十",
    "十一","十二","十三","十四","十五","十六","十七","十八","十九","二十","廿一","廿二",
    "廿三","廿四","廿五","廿六","廿七","廿八","廿九","三十"};

static void date_text(GDateTime *now,char *out,gsize size) {
    g_snprintf(out,size,"%d月%d日周%s",g_date_time_get_month(now),g_date_time_get_day_of_month(now),
        week[g_date_time_get_day_of_week(now)-1]);
    UErrorCode status=U_ZERO_ERROR;
    const char *id=g_time_zone_get_identifier(g_date_time_get_timezone(now));
    UChar zone[128]; int n=0;
    while(id[n] && n<127) { zone[n]=(unsigned char)id[n]; n++; }
    if(id[n]) return;
    UCalendar *cal=ucal_open(zone,n,"zh_CN@calendar=chinese",UCAL_DEFAULT,&status);
    if(U_SUCCESS(status)) {
        ucal_setMillis(cal,g_date_time_to_unix(now)*1000.,&status);
        int y=ucal_get(cal,UCAL_YEAR,&status)-1,m=ucal_get(cal,UCAL_MONTH,&status);
        int d=ucal_get(cal,UCAL_DATE,&status)-1, leap=ucal_get(cal,UCAL_IS_LEAP_MONTH,&status);
        if(U_SUCCESS(status)&&y>=0&&y<60&&m>=0&&m<12&&d>=0&&d<30) {
            gsize used=strlen(out);
            g_snprintf(out+used,size-used," · %s%s年%s%s月%s",stems[y%10],branches[y%12],
                leap?"闰":"",months[m],days[d]);
        }
    }
    if(cal) ucal_close(cal);
}

static double deg(double x) { return x*180./G_PI; }
static double rad(double x) { return x*G_PI/180.; }
/* Approximate solar sunset, using the local calendar date and UTC offset at noon. */
static int sunset(GDateTime *now,double lat,double lon) {
    double t=2*G_PI/365.*(g_date_time_get_day_of_year(now)-1);
    double eq=229.18*(.000075+.001868*cos(t)-.032077*sin(t)-.014615*cos(2*t)-.040849*sin(2*t));
    double dec=.006918-.399912*cos(t)+.070257*sin(t)-.006758*cos(2*t)+.000907*sin(2*t)
        -.002697*cos(3*t)+.00148*sin(3*t);
    double arg=(cos(rad(90.833))-sin(rad(lat))*sin(dec))/(cos(rad(lat))*cos(dec));
    if(arg < -1 || arg > 1) return -1;
    g_autoptr(GDateTime) noon=g_date_time_new(g_date_time_get_timezone(now),
        g_date_time_get_year(now),g_date_time_get_month(now),g_date_time_get_day_of_month(now),12,0,0);
    if(!noon) return -1;
    double local=720-4*lon-eq+4*deg(acos(arg))+g_date_time_get_utc_offset(noon)/(60.*G_TIME_SPAN_SECOND);
    return ((int)lround(local)%1440+1440)%1440;
}
static void rgb(cairo_t *cr,double r,double g,double b) { cairo_set_source_rgb(cr,r,g,b); }
static PangoLayout *layout(cairo_t *cr,const char *s,double size,int weight) {
    PangoLayout *p=pango_cairo_create_layout(cr);
    PangoFontDescription *f=pango_font_description_from_string("sans-serif");
    pango_font_description_set_absolute_size(f,size*PANGO_SCALE);
    pango_font_description_set_weight(f,weight);
    pango_layout_set_font_description(p,f);
    pango_font_description_free(f);
    pango_layout_set_text(p,s,-1);
    return p;
}
static void label(cairo_t *cr,const char *s,double x,double y,double size,double max) {
    g_autoptr(PangoLayout) p=layout(cr,s,size,PANGO_WEIGHT_SEMIBOLD);
    PangoRectangle b;
    pango_layout_get_pixel_extents(p,&b,NULL);
    double scale=b.width>max?max/b.width:1.;
    cairo_save(cr); cairo_translate(cr,x,y); cairo_scale(cr,scale,scale);
    cairo_move_to(cr,-b.width/2.-b.x,-b.height/2.-b.y);
    pango_cairo_show_layout(cr,p); cairo_restore(cr);
}
static void number(cairo_t *cr,const char *s) {
    g_autoptr(PangoLayout) p=layout(cr,s,354,PANGO_WEIGHT_ULTRABOLD);
    PangoAttrList *a=pango_attr_list_new();
    pango_attr_list_insert(a,pango_attr_font_features_new("tnum=1"));
    pango_layout_set_attributes(p,a); pango_attr_list_unref(a);
    PangoRectangle b; pango_layout_get_pixel_extents(p,&b,NULL);
    const double scale=MIN(950./MAX(1,b.width),255./MAX(1,b.height));
    cairo_save(cr); cairo_translate(cr,600,257); cairo_scale(cr,scale,scale);
    cairo_move_to(cr,-b.width/2.-b.x,-b.height/2.-b.y);
    pango_cairo_layout_path(cr,p);
    cairo_pattern_t *gradient=cairo_pattern_create_linear(0,-b.height/2.,0,b.height/2.);
    cairo_pattern_add_color_stop_rgb(gradient,0,.075,.57,.75);
    cairo_pattern_add_color_stop_rgb(gradient,.55,.012,.35,.55);
    cairo_pattern_add_color_stop_rgb(gradient,1,.028,.44,.64);
    cairo_set_source(cr,gradient); cairo_fill_preserve(cr); cairo_pattern_destroy(gradient);
    cairo_set_source_rgba(cr,.27,.84,.96,.78); cairo_set_line_width(cr,1.7); cairo_stroke(cr);
    cairo_restore(cr);
}
static void circle(cairo_t *cr,double x,double y,double radius) {
    cairo_new_sub_path(cr); cairo_arc(cr,x,y,radius,0,2*G_PI);
}
static void icons(cairo_t *cr) {
    cairo_set_line_width(cr,4); cairo_set_line_cap(cr,CAIRO_LINE_CAP_ROUND);
    cairo_move_to(cr,309,510); cairo_line_to(cr,351,510);
    cairo_move_to(cr,318,504); cairo_arc(cr,330,504,12,G_PI,2*G_PI);
    cairo_move_to(cr,330,490); cairo_line_to(cr,330,477);
    cairo_move_to(cr,324,484); cairo_line_to(cr,330,490); cairo_line_to(cr,336,484);
    cairo_stroke(cr);
    circle(cr,870,497,18); cairo_stroke(cr);
    cairo_move_to(cr,870,486); cairo_line_to(cr,870,499); cairo_line_to(cr,861,499);
    cairo_move_to(cr,851,481); cairo_line_to(cr,858,475);
    cairo_move_to(cr,889,481); cairo_line_to(cr,882,475);
    cairo_move_to(cr,857,510); cairo_line_to(cr,853,516);
    cairo_move_to(cr,883,510); cairo_line_to(cr,887,516); cairo_stroke(cr);
}
static void draw(cairo_t *cr,int w,int h,Clock *state,GDateTime *now,gint64 mono) {
    rgb(cr,.006,.011,.017); cairo_paint(cr);
    const double scale=MIN(w/W,h/H);
    cairo_translate(cr,(w-W*scale)/2,(h-H*scale)/2); cairo_scale(cr,scale,scale);
    char text[192];
    if(state->show_lunar) date_text(now,text,sizeof text);
    else g_snprintf(text,sizeof text,"%d月%d日周%s",g_date_time_get_month(now),
        g_date_time_get_day_of_month(now),week[g_date_time_get_day_of_week(now)-1]);
    rgb(cr,.23,.74,.86); label(cr,text,600,64,52,1000);
    g_autofree char *time=g_date_time_format(now,"%H:%M");
    number(cr,time);
    rgb(cr,.046,.16,.20);
    for(int x=330;x<=870;x+=270) { circle(cr,x,524,85); cairo_fill(cr); }
    rgb(cr,.006,.011,.017); circle(cr,600,524,54); cairo_fill(cr);
    rgb(cr,.23,.74,.86); icons(cr);
    const int mins=state->daylight_configured?sunset(now,state->lat,state->lon):-1;
    if(mins>=0) g_snprintf(text,sizeof text,"%02d:%02d",mins/60,mins%60);
    else g_strlcpy(text,state->daylight_configured?"无日落":"未设位置",sizeof text);
    label(cr,text,330,548,mins>=0?43:28,137);
    if(state->armed) g_snprintf(text,sizeof text,"%02d:%02d",state->alarm_minute/60,state->alarm_minute%60);
    else g_strlcpy(text,"关闭",sizeof text);
    label(cr,text,870,550,42,137);
    gint64 left=MAX(0,(state->timer_until-mono+G_TIME_SPAN_SECOND-1)/G_TIME_SPAN_SECOND);
    double fraction=state->timer_until>0?CLAMP(left/(state->timer_minutes*60.),0.,1.):.08;
    cairo_set_line_cap(cr,CAIRO_LINE_CAP_ROUND); cairo_set_line_width(cr,22);
    cairo_new_sub_path(cr);
    cairo_arc(cr,600,524,70,-G_PI/2,-G_PI/2+2*G_PI*fraction); cairo_stroke(cr);
    if(state->timer_until>0) {
        g_snprintf(text,sizeof text,"%02d:%02d",(int)(left/60),(int)(left%60));
        label(cr,text,600,524,26,95);
    } else {
        cairo_set_line_width(cr,10);
        cairo_move_to(cr,580,524); cairo_line_to(cr,622,524);
        cairo_move_to(cr,605,507); cairo_line_to(cr,622,524); cairo_line_to(cr,605,541); cairo_stroke(cr);
    }
    if(state->notice[0]) label(cr,state->notice,600,647,24,1060);
}

static gint64 schedule_alarm(GDateTime *now,int minute) {
    for(int day=0;day<3;day++) {
        g_autoptr(GDateTime) date=g_date_time_add_days(now,day);
        if(!date) continue;
        g_autoptr(GDateTime) alarm=g_date_time_new(g_date_time_get_timezone(now),
            g_date_time_get_year(date),g_date_time_get_month(date),g_date_time_get_day_of_month(date),
            minute/60,minute%60,0);
        if(alarm && g_date_time_compare(alarm,now)>0) return g_date_time_to_unix(alarm);
    }
    return 0;
}
static void notify(Clock *s,const char *title) {
    g_strlcpy(s->notice,title,sizeof s->notice);
    g_autoptr(GNotification) n=g_notification_new(title);
    g_notification_set_priority(n,G_NOTIFICATION_PRIORITY_HIGH);
    g_application_send_notification(G_APPLICATION(s->app),"clock",n);
    gtk_widget_error_bell(s->canvas);
}
static gboolean tick(gpointer data);
static void arm_tick(Clock *s) {
    g_autoptr(GDateTime) now=g_date_time_new_now_local();
    gint64 inside=g_date_time_get_second(now)*1000+g_date_time_get_microsecond(now)/1000;
    guint delay=(s->timer_until||s->armed)?250:(guint)(60000-inside);
    s->tick_id=g_timeout_add(MAX(1,delay),tick,s);
}
static gboolean tick(gpointer data) {
    Clock *s=data;
    s->tick_id=0;
    if(s->timer_until && g_get_monotonic_time()>=s->timer_until) { s->timer_until=0; notify(s,"倒计时结束"); }
    gint64 wall=g_get_real_time()/G_TIME_SPAN_SECOND;
    if(s->armed && s->alarm_until && wall>=s->alarm_until) {
        s->armed=FALSE; s->alarm_until=0; notify(s,"闹钟时间到了");
    }
    gtk_widget_queue_draw(s->canvas);
    arm_tick(s);
    return G_SOURCE_REMOVE;
}
static void on_draw(GtkDrawingArea *area,cairo_t *cr,int w,int h,gpointer data) {
    (void)area; g_autoptr(GDateTime) now=g_date_time_new_now_local();
    draw(cr,w,h,data,now,g_get_monotonic_time());
}
static void toggle(Clock *s,gboolean timer) {
    s->notice[0]=0;
    if(timer) s->timer_until=s->timer_until?0:g_get_monotonic_time()+s->timer_minutes*G_TIME_SPAN_MINUTE;
    else if(s->alarm_minute<0) g_strlcpy(s->notice,"用 --alarm HH:MM 设置闹钟",sizeof s->notice);
    else {
        g_autoptr(GDateTime) now=g_date_time_new_now_local();
        s->alarm_until=s->armed?0:schedule_alarm(now,s->alarm_minute);
        s->armed=s->alarm_until>0;
    }
    gtk_widget_queue_draw(s->canvas);
    if(s->tick_id) g_source_remove(s->tick_id);
    arm_tick(s);
}
static gboolean key_press(GtkEventControllerKey *event,guint key,guint code,GdkModifierType mods,gpointer data) {
    (void)event;(void)code;(void)mods;
    Clock *s=data;
    switch(key) {
    case GDK_KEY_T: case GDK_KEY_t: toggle(s,TRUE); return TRUE;
    case GDK_KEY_A: case GDK_KEY_a: toggle(s,FALSE); return TRUE;
    case GDK_KEY_Escape: g_application_quit(G_APPLICATION(s->app)); return TRUE;
    default: return FALSE;
    }
}
static void click(GtkGestureClick *gesture,int n,double x,double y,gpointer data) {
    (void)gesture; if(n!=1) return;
    Clock *s=data; double w=gtk_widget_get_width(s->canvas),h=gtk_widget_get_height(s->canvas);
    double scale=MIN(w/W,h/H); if(scale<=0) return;
    x=(x-(w-W*scale)/2)/scale; y=(y-(h-H*scale)/2)/scale;
    for(int center=600;center<=870;center+=270)
        if(hypot(x-center,y-524)<=85) toggle(s,center==600);
}
static gboolean make_window(GtkApplication *app,Clock *s,const DesktopConfig *cfg) {
    GtkWidget *win=gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(win),"JWM 桌面时钟");
    gtk_window_set_default_size(GTK_WINDOW(win),1000,567);
    if(!cfg) gtk_widget_set_size_request(win,420,240);
    s->canvas=gtk_drawing_area_new();
    gtk_drawing_area_set_draw_func(GTK_DRAWING_AREA(s->canvas),on_draw,s,NULL);
    gtk_window_set_child(GTK_WINDOW(win),s->canvas);
    GtkGesture *mouse=gtk_gesture_click_new();
    gtk_gesture_single_set_button(GTK_GESTURE_SINGLE(mouse),GDK_BUTTON_PRIMARY);
    g_signal_connect(mouse,"pressed",G_CALLBACK(click),s);
    gtk_widget_add_controller(s->canvas,GTK_EVENT_CONTROLLER(mouse));
    GtkEventController *keys=gtk_event_controller_key_new();
    g_signal_connect(keys,"key-pressed",G_CALLBACK(key_press),s);
    gtk_widget_add_controller(win,keys);
    if(cfg && !desktop_prepare(GTK_WINDOW(win),cfg)) {
        g_printerr("No supported desktop surface; ordinary windows are not used as a fallback.\n");
        gtk_window_destroy(GTK_WINDOW(win)); s->canvas=NULL;
        return FALSE;
    }
    s->window=GTK_WINDOW(win);
    if(cfg) desktop_present(s->window);
    else {
        if(s->fullscreen) gtk_window_fullscreen(s->window);
        gtk_window_present(s->window);
    }
    arm_tick(s);
    return TRUE;
}
static void refresh_desktop(Clock *s) {
    DesktopConfig cfg=desktop_config(s->config_file);
    if(!cfg.enabled) {
        s->desktop_failed=FALSE;
        if(s->window) {
            if(s->tick_id) { g_source_remove(s->tick_id); s->tick_id=0; }
            gtk_window_destroy(s->window); s->window=NULL; s->canvas=NULL;
            s->timer_until=0; s->alarm_until=0; s->armed=FALSE; s->notice[0]=0;
        }
        return;
    }
    s->show_lunar=cfg.show_lunar;
    s->daylight_configured=cfg.has_sunset;
    s->lat=cfg.latitude; s->lon=cfg.longitude;
    if(s->canvas) gtk_widget_queue_draw(s->canvas);
    if(!s->window&&!s->desktop_failed) s->desktop_failed=!make_window(s->app,s,&cfg);
}
static void on_config(GFileMonitor *monitor,GFile *file,GFile *other,GFileMonitorEvent event,gpointer data) {
    (void)monitor;(void)event;
    Clock *s=data;
    g_autoptr(GFile) config=g_file_new_for_path(s->config_file);
    if(g_file_equal(file,config)||(other&&g_file_equal(other,config))) refresh_desktop(s);
}
static void activate(GtkApplication *app,gpointer data) {
    Clock *s=data;
    if(!s->desktop) {
        GtkWindow *existing=gtk_application_get_active_window(app);
        if(existing) gtk_window_present(existing);
        else make_window(app,s,NULL);
        return;
    }
    if(!s->config_monitor) {
        g_autofree char *dir=g_path_get_dirname(s->config_file);
        g_autoptr(GFile) folder=g_file_new_for_path(dir);
        g_autoptr(GError) error=NULL;
        s->config_monitor=g_file_monitor_directory(folder,G_FILE_MONITOR_WATCH_MOVES,NULL,&error);
        if(!s->config_monitor) { g_printerr("%s\n",error->message); return; }
        g_signal_connect(s->config_monitor,"changed",G_CALLBACK(on_config),s);
        g_application_hold(G_APPLICATION(app));
    }
    refresh_desktop(s);
}
static gboolean parse_time(const char *p,int *minutes) {
    if(strlen(p)!=5||p[2]!=':'||!g_ascii_isdigit(p[0])||!g_ascii_isdigit(p[1])||
       !g_ascii_isdigit(p[3])||!g_ascii_isdigit(p[4])) return FALSE;
    int h=10*(p[0]-'0')+p[1]-'0',m=10*(p[3]-'0')+p[4]-'0';
    if(h>=24||m>=60)return FALSE;
    *minutes=h*60+m; return TRUE;
}
static gboolean parse_number(const char *p,double lo,double hi,double *number) {
    char *end; double n=g_ascii_strtod(p,&end);
    if(end==p||*end||!isfinite(n)||n<lo||n>hi) return FALSE;
    *number=n; return TRUE;
}
int main(int argc,char **argv) {
    Clock s={.alarm_minute=-1,.timer_minutes=25};
    gboolean self=FALSE, lat=FALSE,lon=FALSE; const char *png=NULL;
    int enable=-1;
    gboolean status_only=FALSE;
    for(int i=1;i<argc;i++) {
        const char *a=argv[i];
        if(!strcmp(a,"--desktop-capabilities") && argc==2) {
#ifdef HAVE_LAYER_SHELL
            puts("x11-desktop=yes\nwayland-layer-shell=yes");
#else
            puts("x11-desktop=yes\nwayland-layer-shell=no");
#endif
            return 0;
        }
        if(!strcmp(a,"--self-test")) self=TRUE;
        else if(!strcmp(a,"--fullscreen")) s.fullscreen=TRUE;
        else if(!strcmp(a,"--lunar")) s.show_lunar=TRUE;
        else if(!strcmp(a,"--desktop")) s.desktop=TRUE;
        else if(!strcmp(a,"--desktop-enable")) enable=1;
        else if(!strcmp(a,"--desktop-disable")) enable=0;
        else if(!strcmp(a,"--desktop-status")) status_only=TRUE;
        else if(!strcmp(a,"--preview")&&i+1<argc) png=argv[++i];
        else if(!strcmp(a,"--alarm")&&i+1<argc&&parse_time(argv[++i],&s.alarm_minute)) s.armed=TRUE;
        else if(!strcmp(a,"--latitude")&&i+1<argc&&parse_number(argv[++i],-89.9,89.9,&s.lat)) lat=TRUE;
        else if(!strcmp(a,"--longitude")&&i+1<argc&&parse_number(argv[++i],-180.,180.,&s.lon)) lon=TRUE;
        else {
            fprintf(stderr,"Usage: %s [--desktop | --desktop-enable | --desktop-disable | --desktop-status | --fullscreen] [--lunar] [--alarm HH:MM] [--latitude N --longitude E] [--preview PNG | --self-test | --desktop-capabilities]\n",argv[0]);
            return !strcmp(a,"--help")?0:2;
        }
    }
    if(lat!=lon) { fputs("Provide both latitude and longitude.\n",stderr); return 2; }
    s.daylight_configured=lat&&lon;

    if(s.desktop&&s.fullscreen) { fputs("Desktop mode cannot use fullscreen.\n",stderr); return 2; }
    g_autofree char *config_dir=NULL;
    g_autofree char *config_file=NULL;
    if((s.desktop&&!png&&!self)||enable>=0||status_only) {
        config_dir=g_build_filename(g_get_user_config_dir(),"jwm","desktop-clock",NULL);
        config_file=g_build_filename(config_dir,"clock.ini",NULL);
        if(!status_only&&g_mkdir_with_parents(config_dir,0700)<0) { perror(config_dir); return 1; }
        s.config_file=config_file;
    }
    if(status_only) {
        if(enable>=0||png||self||s.desktop||s.fullscreen) return 2;
        puts(desktop_config(config_file).enabled?"enabled":"disabled");
        return 0;
    }
    if(enable>=0) {
        g_autoptr(GError) error=NULL;
        if(!set_desktop_enabled(config_file,enable,&error)) {
            g_printerr("%s\n",error->message); return 1;
        }
        return 0;
    }
    if(self||png) {
        g_autoptr(GTimeZone) z=g_time_zone_new_identifier("Asia/Shanghai");
        g_autoptr(GDateTime) now=g_date_time_new(z,2026,12,16,8,5,0);
        char date[192]; date_text(now,date,sizeof date);
        if(self) {
            g_assert_cmpstr(date,==,"12月16日周三 · 丙午年冬月初八");
            g_assert_cmpint(sunset(now,31.2304,121.4737),>=,16*60+40);
            g_assert_cmpint(sunset(now,31.2304,121.4737),<=,17*60+15);
            g_assert_cmpint(sunset(now,89,0),==,-1);
            g_assert_cmpint(schedule_alarm(now,8*60+6)-g_date_time_to_unix(now),==,60);
            g_assert_cmpint(schedule_alarm(now,8*60+5)-g_date_time_to_unix(now),==,86400);
            int m; g_assert_true(parse_time("23:59",&m)); g_assert_cmpint(m,==,1439);
            g_assert_false(parse_time("24:00",&m)); g_assert_false(parse_time("12:60",&m));
            puts("PASS local date, lunar date, sunset, polar night, alarm rollover and time parsing");
        }
        if(png) {
            int width=s.desktop?460:1200, height=s.desktop?261:680;
            cairo_surface_t *image=cairo_image_surface_create(CAIRO_FORMAT_ARGB32,width,height);
            cairo_t *cr=cairo_create(image);
            draw(cr,width,height,&s,now,0);
            cairo_destroy(cr);
            cairo_status_t status=cairo_surface_write_to_png(image,png);
            cairo_surface_destroy(image); return status!=CAIRO_STATUS_SUCCESS;
        }
        return 0;
    }
    if(s.armed) {
        g_autoptr(GDateTime) now=g_date_time_new_now_local();
        s.alarm_until=schedule_alarm(now,s.alarm_minute);
        s.armed=s.alarm_until>0;
    }
    g_autoptr(GtkApplication) app=gtk_application_new(s.desktop?"org.jwm.DesktopClock.Widget":"org.jwm.DesktopClock",G_APPLICATION_DEFAULT_FLAGS);
    s.app=app;
    g_signal_connect(app,"activate",G_CALLBACK(activate),&s);
    int status=g_application_run(G_APPLICATION(app),1,argv);
    if(s.tick_id) g_source_remove(s.tick_id);
    g_clear_object(&s.config_monitor);
    return status;
}
