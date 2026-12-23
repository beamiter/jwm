#include <gtk/gtk.h>
#include <pango/pangocairo.h>
#include <unicode/ucal.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include <glib/gstdio.h>
#include "clock.h"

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

static void draw(cairo_t *cr,int w,int h,Clock *s,ClockControl hover,GDateTime *now,gint64 mono) {
    char date[192],sun[32],alarm[32],timer[32];
    if(s->show_lunar) date_text(now,date,sizeof date);
    else g_snprintf(date,sizeof date,"%d月%d日   星期%s",g_date_time_get_month(now),
        g_date_time_get_day_of_month(now),week[g_date_time_get_day_of_week(now)-1]);
    g_autofree char *time=g_date_time_format(now,"%H:%M");
    ClockPlan plan=s->plan;
    int mins=solar_time(now,plan.place,FALSE);
    if(mins>=0) g_snprintf(sun,sizeof sun,"%02d:%02d",mins/60,mins%60);
    else g_strlcpy(sun,plan.place.set?"无日落":"设置位置",sizeof sun);
    if(plan.alarm.due) format_alarm(alarm,sizeof alarm,plan.alarm.due);
    else g_strlcpy(alarm,"设置闹钟",sizeof alarm);
    gint64 left=remaining_us(plan.timer,mono);
    format_duration(timer,sizeof timer,left);
    const char *notice=s->notice;
    if(!*notice) {
        if(s->alerts==(TIMER_ALERT|ALARM_ALERT)) notice="倒计时结束 · 闹钟时间到了";
        else if(s->alerts&TIMER_ALERT) notice="倒计时结束 · 点击计时器查看";
        else if(s->alerts&ALARM_ALERT) notice="闹钟时间到了 · 点击闹钟查看";
        else if(plan.timer.paused) notice="倒计时已暂停";
        else if(plan.alarm.snoozed) notice="闹钟已稍后提醒";
    }
    ClockFace face={.theme=&s->theme,.glass=s->glass,.armed=plan.alarm.due>0,.date=date,.time=time,
        .sunset=sun,.alarm=alarm,.timer=timer,.notice=notice,.hover=hover,
        .paused=plan.timer.paused>0,
        .remaining=plan.timer.end?CLAMP(left/(plan.timer.seconds*1000000.),0.,1.):0};
    draw_face(cr,w,h,&face);
}

static void check_face(GDateTime *now) {
    Clock s={.theme=CLOCK_THEME_DEFAULT,.plan=DEFAULT_PLAN};
    cairo_surface_t *surface=cairo_image_surface_create(CAIRO_FORMAT_ARGB32,460,261);
    cairo_t *cr=cairo_create(surface);
    /* Reuse the same buffer so returning to transparent must clear old glass. */
    for(int mode=1;mode>=0;mode--) {
        s.glass=mode;
        draw(cr,460,261,&s,CONTROL_NONE,now,0);
        cairo_surface_flush(surface);
        const guint32 *pixels=(const guint32 *)cairo_image_surface_get_data(surface);
        int stride=cairo_image_surface_get_stride(surface)/4;
        guint alpha=pixels[100*stride+28]>>24;
        g_assert_cmpuint(pixels[0]>>24,==,0);
        g_assert_cmpuint(alpha,<,255);
        g_assert_cmpint(alpha>0,==,mode);
        g_assert_cmpuint(pixels[207*stride+230]>>24,>,200);
    }
    cairo_destroy(cr);
    cairo_surface_destroy(surface);
    g_assert_cmpint(face_hit(460,261,230,207),==,CONTROL_TIMER);
    g_assert_cmpint(face_hit(920,600,712,453),==,CONTROL_ALARM);
    g_assert_cmpint(face_hit(460,261,104,207),==,CONTROL_LOCATION);
    g_assert_cmpint(face_hit(460,261,230,110),==,CONTROL_NONE);
    puts("PASS transparent alpha, rounded glass, clear on switch and scaled controls");
}
static void sync_outputs(Clock *s);
static void queue_faces(Clock *s) {
    for(guint i=0;i<s->views->len;i++) {
        ClockView *view=s->views->pdata[i];
        gtk_widget_queue_draw(view->canvas);
    }
}
static void bell(Clock *s) {
    if(!s->views->len) return;
    ClockView *view=s->views->pdata[0];
    gtk_widget_error_bell(view->canvas);
}
static void theme_ready(GObject *source,GAsyncResult *result,gpointer data) {
    (void)source;
    Clock *s=data;
    s->theme_pending=FALSE;
    g_autofree ClockTheme *next=g_task_propagate_pointer(G_TASK(result),NULL);
    if(next && memcmp(&s->theme,next,sizeof *next)!=0) {
        s->theme=*next;
        editor_style(s);
        queue_faces(s);
    }
}
static gboolean refresh_theme(gpointer data) {
    Clock *s=data;
    if(s->views->len&&!s->theme_pending) {
        s->theme_pending=TRUE;
        clock_theme_request(theme_ready,s);
    }
    return G_SOURCE_CONTINUE;
}
static void redraw(Clock *s) {
    queue_faces(s);
    editor_sync(s);
}
static void stop_chime(Clock *s) {
    if(!s->sound) return;
    g_subprocess_force_exit(s->sound);
    g_clear_object(&s->sound);
}
static void withdraw(Clock *s,Alerts alert) {
    if(!(s->alerts&alert)) return;
    if(alert&TIMER_ALERT) g_application_withdraw_notification(G_APPLICATION(s->app),"timer");
    if(alert&ALARM_ALERT) g_application_withdraw_notification(G_APPLICATION(s->app),"alarm");
    s->alerts&=~alert;
    if(!s->alerts) stop_chime(s);
}
void clock_dismiss(Clock *s,Alerts alert) {
    withdraw(s,alert);
    redraw(s);
}
static void notify(Clock *s,Alerts alert) {
    gboolean alarm=alert==ALARM_ALERT;
    s->alerts|=alert;
    g_autoptr(GNotification) n=g_notification_new(alarm?"闹钟时间到了":"倒计时结束");
    g_notification_set_priority(n,G_NOTIFICATION_PRIORITY_HIGH);
    if(alarm) g_notification_add_button(n,"稍后 5 分钟","app.snooze");
    g_notification_add_button(n,"知道了",alarm?"app.dismiss-alarm":"app.dismiss-timer");
    g_application_send_notification(G_APPLICATION(s->app),alarm?"alarm":"timer",n);
}
static void chime_done(GObject *player,GAsyncResult *result,gpointer data) {
    Clock *s=data;
    gboolean success=g_subprocess_wait_check_finish(G_SUBPROCESS(player),result,NULL);
    if(s->sound!=G_SUBPROCESS(player)) return;
    g_clear_object(&s->sound);
    if(!success) bell(s);
}
static void play_chime(Clock *s) {
    /* Use the user's sound theme and volume. A missing player must not
     * prevent the on-screen alert or a recurring alarm's next deadline. */
    if(s->sound) return;
    s->sound=g_subprocess_new(G_SUBPROCESS_FLAGS_STDERR_SILENCE,NULL,
        "canberra-gtk-play","-i","alarm-clock-elapsed",NULL);
    if(s->sound) g_subprocess_wait_check_async(s->sound,NULL,chime_done,s);
    else bell(s);
}
static gboolean tick(gpointer data);
static void arm_tick(Clock *s) {
    if(s->tick_id) { g_source_remove(s->tick_id); s->tick_id=0; }
    if(!s->enabled) return;
    gint64 wall=g_get_real_time();
    gint64 delay=G_TIME_SPAN_MINUTE-wall%G_TIME_SPAN_MINUTE;
    if(s->plan.timer.end) {
        gint64 left=remaining_us(s->plan.timer,g_get_monotonic_time());
        gint64 edge=left?(left-1)%G_TIME_SPAN_SECOND+1:1;
        delay=MIN(delay,edge);
    }
    if(s->plan.alarm.due) {
        delay=MIN(delay,s->plan.alarm.due*G_TIME_SPAN_SECOND-wall);
        delay=MIN(delay,5*G_TIME_SPAN_SECOND);
    }
    s->tick_id=g_timeout_add((guint)MAX(1,(delay+999)/1000),tick,s);
}
static gboolean tick(gpointer data) {
    Clock *s=data;
    s->tick_id=0;
    g_autoptr(GDateTime) now=g_date_time_new_now_local();
    Alerts fired=check_deadlines(&s->plan,now,g_get_monotonic_time());
    if(fired) {
        PlanChange change=0;
        if(fired&TIMER_ALERT) { notify(s,TIMER_ALERT); change|=SAVE_TIMER; }
        if(fired&ALARM_ALERT) { notify(s,ALARM_ALERT); change|=SAVE_ALARM; }
        g_autoptr(GError) error=NULL;
        if(s->desktop&&!save_plan(s->config_file,&s->plan,change,&error))
            g_warning("Cannot update clock deadlines: %s",error->message);
        play_chime(s);
    }
    redraw(s);
    arm_tick(s);
    return G_SOURCE_REMOVE;
}
gboolean clock_commit(Clock *s,ClockPlan plan,PlanChange change) {
    g_autoptr(GError) error=NULL;
    if(s->desktop&&!save_plan(s->config_file,&plan,change,&error)) {
        g_warning("Cannot save clock settings: %s",error->message);
        g_strlcpy(s->notice,"无法保存，请检查时钟配置文件",sizeof s->notice);
        redraw(s);
        return FALSE;
    }
    s->notice[0]=0;
    s->plan=plan;
    if(change&SAVE_LOCATION) s->location_override=FALSE;
    if(change&SAVE_TIMER) withdraw(s,TIMER_ALERT);
    if(change&SAVE_ALARM) withdraw(s,ALARM_ALERT);
    arm_tick(s);
    redraw(s);
    return TRUE;
}
void clock_snooze(Clock *s) {
    if(!(s->alerts&ALARM_ALERT)) return;
    ClockPlan plan=s->plan;
    plan.alarm.due=g_get_real_time()/G_TIME_SPAN_SECOND+300;
    plan.alarm.snoozed=TRUE;
    clock_commit(s,plan,SAVE_ALARM);
}
static void alert_action(GSimpleAction *action,GVariant *parameter,gpointer data) {
    (void)parameter;
    Clock *s=data;
    const char *name=g_action_get_name(G_ACTION(action));
    if(!strcmp(name,"snooze")) clock_snooze(s);
    else clock_dismiss(s,!strcmp(name,"dismiss-alarm")?ALARM_ALERT:TIMER_ALERT);
}
static void on_draw(GtkDrawingArea *area,cairo_t *cr,int w,int h,gpointer data) {
    (void)area;
    g_autoptr(GDateTime) now=g_date_time_new_now_local();
    ClockView *view=data;
    draw(cr,w,h,view->clock,view->hover,now,g_get_monotonic_time());
}
static void quick_timer(Clock *s) {
    ClockPlan plan=s->plan;
    timer_toggle(&plan.timer,g_get_monotonic_time());
    clock_commit(s,plan,SAVE_TIMER);
}
static void apply_background(Clock *s,gboolean glass) {
    if(s->glass==glass) return;
    s->glass=glass;
    if(s->desktop) for(guint i=0;i<s->views->len;i++) {
        ClockView *view=s->views->pdata[i];
        desktop_background(view->window,glass);
    }
    queue_faces(s);
}
static void switch_background(Clock *s) {
    if(s->desktop) {
        g_autoptr(GError) error=NULL;
        if(!set_desktop_setting(s->config_file,"Background",s->glass?"transparent":"liquid-glass",&error)) {
            g_printerr("%s\n",error->message);
            return;
        }
        s->background_override=FALSE;
    }
    apply_background(s,!s->glass);
}
static void cancel_drag(ClockView *view) {
    if(!view->drag_armed) return;
    view->drag_armed=FALSE;
    view->dragging=FALSE;
    view->top=view->drag_top;
    view->right=view->drag_right;
    desktop_position(view->window,&view->output,view->top,view->right);
    gtk_widget_set_cursor_from_name(view->canvas,"grab");
}
static gboolean cancel_pointer_drag(GtkEventControllerLegacy *controller,GdkEvent *event,gpointer data) {
    (void)controller;
    ClockView *view=data;
    if(view->drag_armed && gdk_event_get_event_type(event)==GDK_BUTTON_PRESS &&
       gdk_button_event_get_button(event)==GDK_BUTTON_SECONDARY) {
        cancel_drag(view);
        gtk_event_controller_reset(GTK_EVENT_CONTROLLER(view->drag));
        return TRUE;
    }
    return FALSE;
}
static void clamp_view_position(ClockView *view) {
    int width=MIN(view->clock->layout.width,MIN(view->output.geometry.width,
        view->output.geometry.height*1200/680));
    int height=(width*680+1199)/1200;
    desktop_clamp_position(&view->output,width,height,&view->top,&view->right);
}
static void drag_begin(GtkGestureDrag *gesture,double x,double y,gpointer data) {
    ClockView *view=data;
    if(!view->clock->desktop || face_hit(gtk_widget_get_width(view->canvas),
        gtk_widget_get_height(view->canvas),x,y)!=CONTROL_NONE) {
        gtk_gesture_set_state(GTK_GESTURE(gesture),GTK_EVENT_SEQUENCE_DENIED);
        return;
    }
    view->drag_armed=TRUE;
    view->dragging=FALSE;
    view->drag_top=view->top;
    view->drag_right=view->right;
    view->press_x=x;
    view->press_y=y;
    view->root_drag=desktop_pointer_position(view->window,&view->output,&view->drag_x,&view->drag_y);
}
static void drag_update(GtkGestureDrag *gesture,double dx,double dy,gpointer data) {
    ClockView *view=data;
    if(!view->drag_armed) return;
    double top,right;
    double px,py;
    if(view->root_drag && desktop_pointer_position(view->window,&view->output,&px,&py)) {
        dx=px-view->drag_x;
        dy=py-view->drag_y;
        top=view->drag_top+dy;
        right=view->drag_right-dx;
    } else {
        GdkEventSequence *sequence=gtk_gesture_single_get_current_sequence(GTK_GESTURE_SINGLE(gesture));
        GdkEvent *event=gtk_gesture_get_last_event(GTK_GESTURE(gesture),sequence);
        if(!event||!gdk_event_get_position(event,&px,&py)) return;
        dx=px-view->press_x;
        dy=py-view->press_y;
        top=view->top+dy;
        right=view->right-dx;
    }
    if(!view->dragging && hypot(dx,dy)<4.) return;
    view->dragging=TRUE;
    gtk_gesture_set_state(GTK_GESTURE(gesture),GTK_EVENT_SEQUENCE_CLAIMED);
    view->top=(int)CLAMP(top,0.,(double)G_MAXINT/4);
    view->right=(int)CLAMP(right,0.,(double)G_MAXINT/4);
    clamp_view_position(view);
    desktop_position(view->window,&view->output,view->top,view->right);
    gtk_widget_set_cursor_from_name(view->canvas,"grabbing");
}
static void drag_end(GtkGestureDrag *gesture,double dx,double dy,gpointer data) {
    (void)gesture;(void)dx;(void)dy;
    ClockView *view=data;
    if(!view->drag_armed) return;
    gboolean moved=view->dragging;
    view->drag_armed=FALSE;
    view->dragging=FALSE;
    gtk_widget_set_cursor_from_name(view->canvas,"grab");
    if(!moved) return;
    g_autoptr(GError) error=NULL;
    if(!desktop_save_position(view->clock->config_file,&view->output,view->top,view->right,&error)) {
        view->top=view->drag_top;
        view->right=view->drag_right;
        desktop_position(view->window,&view->output,view->top,view->right);
        g_printerr("Cannot save desktop clock position: %s\n",error->message);
    }
}
static void drag_cancel(GtkGesture *gesture,GdkEventSequence *sequence,gpointer data) {
    (void)gesture;(void)sequence;
    cancel_drag(data);
}
static gboolean key_press(GtkEventControllerKey *event,guint key,guint code,GdkModifierType mods,gpointer data) {
    (void)event;(void)code;(void)mods;
    ClockView *view=data;
    Clock *s=view->clock;
    switch(key) {
    case GDK_KEY_G: case GDK_KEY_g: switch_background(s); return TRUE;
    case GDK_KEY_T: case GDK_KEY_t: quick_timer(s); return TRUE;
    case GDK_KEY_A: case GDK_KEY_a: editor_open(view,CONTROL_ALARM); return TRUE;
    case GDK_KEY_Escape:
        if(view->drag_armed) cancel_drag(view);
        else g_application_quit(G_APPLICATION(s->app));
        return TRUE;
    default: return FALSE;
    }
}
static ClockControl hit(ClockView *view,double x,double y) {
    return face_hit(gtk_widget_get_width(view->canvas),gtk_widget_get_height(view->canvas),x,y);
}
static gboolean tooltip(GtkWidget *widget,int x,int y,gboolean keyboard,GtkTooltip *tip,gpointer data) {
    (void)widget;
    ClockView *view=data;
    Clock *s=view->clock;
    ClockControl control=hit(view,x,y);
    /* GTK can query a position beneath a grabbed shell panel before this
     * canvas receives motion. A tooltip opened then can miss its leave. */
    if(control==CONTROL_NONE || (!keyboard && view->hover!=control)) return FALSE;
    const char *text=NULL;
    char buf[180];
    if(control==CONTROL_LOCATION) {
        const City *city=location_city(s->plan.place);
        if(s->plan.place.set) {
            g_snprintf(buf,sizeof buf,"%s · 日落时间\n点击查看日出和更改位置",city?city->name:"自定义位置");
            text=buf;
        } else text="选择城市或输入经纬度，查看日出日落";
    } else if(control==CONTROL_QUICK) {
        text=s->plan.timer.end?"暂停倒计时":s->plan.timer.paused?"继续倒计时":"开始倒计时";
    } else if(control==CONTROL_TIMER) text="倒计时 · 设置时长、暂停或重置";
    else if(s->plan.alarm.due) {
        g_autoptr(GDateTime) when=g_date_time_new_from_unix_local(s->plan.alarm.due);
        g_autofree char *time=g_date_time_format(when,"%m月%d日 %H:%M");
        g_snprintf(buf,sizeof buf,"下次响铃 · %s\n点击修改或关闭闹钟",time);
        text=buf;
    } else text="设置闹钟和重复日期";
    gtk_tooltip_set_text(tip,text);
    return TRUE;
}
static void motion(GtkEventControllerMotion *controller,double x,double y,gpointer data) {
    (void)controller;
    ClockView *view=data;
    if(view->drag_armed) return;
    ClockControl next=hit(view,x,y);
    if(view->hover==next) return;
    view->hover=next;
    gtk_widget_set_cursor_from_name(view->canvas,next?"pointer":view->clock->desktop?"grab":"default");
    gtk_widget_queue_draw(view->canvas);
}
static void leave(GtkEventControllerMotion *controller,gpointer data) {
    motion(controller,-1,-1,data);
}
static void click(GtkGestureClick *gesture,int n,double x,double y,gpointer data) {
    if(n!=1) return;
    ClockView *view=data;
    Clock *s=view->clock;
    guint button=gtk_gesture_single_get_current_button(GTK_GESTURE_SINGLE(gesture));
    if(button==GDK_BUTTON_SECONDARY && view->drag_armed) {
        cancel_drag(view);
        gtk_event_controller_reset(GTK_EVENT_CONTROLLER(view->drag));
        return;
    }
    if(button==GDK_BUTTON_SECONDARY) switch_background(s);
    if(button!=GDK_BUTTON_PRIMARY) return;
    ClockControl target=hit(view,x,y);
    if(target==CONTROL_QUICK) quick_timer(s);
    else if(target) editor_open(view,target);
}
static gboolean periodic_refresh(gpointer data) {
    /* Some RandR servers do not signal changes to logical monitors which
     * own no connector. Piggyback on the existing theme refresh. */
    Clock *s=data;
    sync_outputs(s);
    return refresh_theme(s);
}
static void startup(GtkApplication *app,gpointer data) {
    (void)app;
    Clock *s=data;
    g_autoptr(GtkCssProvider) provider=gtk_css_provider_new();
    const char css[]="window.jwm-clock, window.jwm-clock > drawingarea {"
                     "background: transparent; box-shadow: none; border: none; }";
#if GTK_CHECK_VERSION(4,12,0)
    gtk_css_provider_load_from_string(provider,css);
#else
    gtk_css_provider_load_from_data(provider,css,-1);
#endif
    gtk_style_context_add_provider_for_display(gdk_display_get_default(),
        GTK_STYLE_PROVIDER(provider),GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
    const GActionEntry actions[]={
        {.name="snooze",.activate=alert_action},{.name="dismiss-alarm",.activate=alert_action},
        {.name="dismiss-timer",.activate=alert_action}
    };
    g_action_map_add_action_entries(G_ACTION_MAP(app),actions,G_N_ELEMENTS(actions),s);
    s->theme_id=g_timeout_add_seconds(15,periodic_refresh,s);
}
static void destroy_view(gpointer data) {
    ClockView *view=data;
    editor_detach(view);
    gtk_window_destroy(view->window);
    g_clear_object(&view->output.monitor);
    g_free(view);
}
static gboolean close_view(GtkWindow *win,ClockView *view) {
    (void)win;
    Clock *s=view->clock;
    if(!s->desktop) {
        if(s->tick_id) { g_source_remove(s->tick_id); s->tick_id=0; }
        s->enabled=FALSE;
        g_ptr_array_remove(s->views,view);
    }
    return TRUE;
}
static void mapped_view(GtkWidget *widget,gpointer data) {
    (void)widget;
    ClockView *view=data;
    if(view->clock->desktop)
        desktop_position(view->window,&view->output,view->top,view->right);
}
static ClockView *make_window(Clock *s,const DesktopOutput *output) {
    GtkWidget *win=gtk_application_window_new(s->app);
    ClockView *view=g_new0(ClockView,1);
    view->clock=s;
    view->window=GTK_WINDOW(win);
    if(output) {
        view->output=*output;
        if(output->monitor) g_object_ref(output->monitor);
    }
    gtk_widget_add_css_class(win,"jwm-clock");
    gtk_window_set_title(view->window,"JWM 桌面时钟");
    gtk_window_set_default_size(view->window,1000,567);
    if(!output) gtk_widget_set_size_request(win,420,240);
    g_signal_connect(win,"close-request",G_CALLBACK(close_view),view);
    if(output) g_signal_connect(win,"map",G_CALLBACK(mapped_view),view);
    view->canvas=gtk_drawing_area_new();
    gtk_drawing_area_set_draw_func(GTK_DRAWING_AREA(view->canvas),on_draw,view,NULL);
    gtk_window_set_child(view->window,view->canvas);
    gtk_widget_set_has_tooltip(view->canvas,TRUE);
    g_signal_connect(view->canvas,"query-tooltip",G_CALLBACK(tooltip),view);
    GtkEventController *pointer=gtk_event_controller_motion_new();
    g_signal_connect(pointer,"motion",G_CALLBACK(motion),view);
    g_signal_connect(pointer,"leave",G_CALLBACK(leave),view);
    gtk_widget_add_controller(view->canvas,pointer);
    GtkGesture *mouse=gtk_gesture_click_new();
    gtk_gesture_single_set_button(GTK_GESTURE_SINGLE(mouse),0);
    g_signal_connect(mouse,"pressed",G_CALLBACK(click),view);
    gtk_widget_add_controller(view->canvas,GTK_EVENT_CONTROLLER(mouse));
    if(output) {
        view->drag=gtk_gesture_drag_new();
        gtk_gesture_single_set_button(GTK_GESTURE_SINGLE(view->drag),GDK_BUTTON_PRIMARY);
        g_signal_connect(view->drag,"drag-begin",G_CALLBACK(drag_begin),view);
        g_signal_connect(view->drag,"drag-update",G_CALLBACK(drag_update),view);
        g_signal_connect(view->drag,"drag-end",G_CALLBACK(drag_end),view);
        g_signal_connect(view->drag,"cancel",G_CALLBACK(drag_cancel),view);
        gtk_widget_add_controller(view->canvas,GTK_EVENT_CONTROLLER(view->drag));
        GtkEventController *cancel=gtk_event_controller_legacy_new();
        gtk_event_controller_set_propagation_phase(cancel,GTK_PHASE_CAPTURE);
        g_signal_connect(cancel,"event",G_CALLBACK(cancel_pointer_drag),view);
        gtk_widget_add_controller(view->canvas,cancel);
    }
    GtkEventController *keys=gtk_event_controller_key_new();
    g_signal_connect(keys,"key-pressed",G_CALLBACK(key_press),view);
    gtk_widget_add_controller(win,keys);
    if(output) {
        DesktopConfig placement=s->layout;
        desktop_load_position(s->config_file,output,&placement.top,&placement.right);
        view->top=placement.top;
        view->right=placement.right;
        clamp_view_position(view);
        placement.top=view->top;
        placement.right=view->right;
        if(!desktop_prepare(view->window,&placement,output)) {
            destroy_view(view);
            return NULL;
        }
        desktop_background(view->window,s->glass);
        desktop_present(view->window);
    } else {
        if(s->fullscreen) gtk_window_fullscreen(view->window);
        gtk_window_present(view->window);
    }
    return view;
}

/* Keep unchanged surfaces (including their hover and editor) across output
 * reordering. The plan, notifications and tick source outlive every view. */
static void sync_outputs(Clock *s) {
    if(!s->enabled||!s->desktop) return;
    g_autoptr(GPtrArray) outputs=desktop_outputs(gdk_display_get_default());
    GPtrArray *old=s->views;
    s->views=g_ptr_array_new_with_free_func(destroy_view);
    for(guint i=0;i<outputs->len;i++) {
        DesktopOutput *out=outputs->pdata[i];
        ClockView *view=NULL;
        for(guint j=0;j<old->len;j++) {
            ClockView *candidate=old->pdata[j];
            DesktopOutput *prev=&candidate->output;
            if(prev->monitor==out->monitor&&prev->randr_id==out->randr_id&&
               prev->scale==out->scale&&gdk_rectangle_equal(&prev->geometry,&out->geometry)) {
                view=g_ptr_array_steal_index_fast(old,j);
                break;
            }
        }
        if(!view) view=make_window(s,out);
        if(view) {
            if(!view->drag_armed) {
                view->top=s->layout.top;
                view->right=s->layout.right;
                desktop_load_position(s->config_file,&view->output,&view->top,&view->right);
                clamp_view_position(view);
                desktop_position(view->window,&view->output,view->top,view->right);
            }
            g_ptr_array_add(s->views,view);
        }
    }
    g_ptr_array_unref(old);
}
static gboolean apply_layout(gpointer data) {
    Clock *s=data;
    s->layout_id=0;
    sync_outputs(s);
    return G_SOURCE_REMOVE;
}
static void queue_layout(Clock *s) {
    if(s->layout_id) g_source_remove(s->layout_id);
    s->layout_id=g_timeout_add(200,apply_layout,s);
}
static void monitors_changed(GListModel *list,guint pos,guint removed,guint added,Clock *s) {
    (void)removed;
    for(guint i=pos;i<pos+added;i++) {
        g_autoptr(GdkMonitor) m=g_list_model_get_item(list,i);
        g_signal_handlers_disconnect_by_data(m,s);
        g_signal_connect_swapped(m,"notify::geometry",G_CALLBACK(queue_layout),s);
        g_signal_connect_swapped(m,"notify::scale-factor",G_CALLBACK(queue_layout),s);
    }
    queue_layout(s);
}
static void refresh_desktop(Clock *s) {
    DesktopConfig cfg=desktop_config(s->config_file);
    if(!cfg.enabled) {
        if(s->enabled) {
            s->enabled=FALSE;
            if(s->tick_id) { g_source_remove(s->tick_id); s->tick_id=0; }
            withdraw(s,ALARM_ALERT|TIMER_ALERT);
            g_ptr_array_set_size(s->views,0);
            s->plan=(ClockPlan)DEFAULT_PLAN;
            s->alarm_override=FALSE; s->location_override=FALSE; s->notice[0]=0;
        }
        return;
    }
    gboolean starting=!s->enabled;
    gboolean resized=cfg.width!=s->layout.width||cfg.top!=s->layout.top||cfg.right!=s->layout.right;
    s->enabled=TRUE;
    s->layout=cfg;
    if(!s->background_override) apply_background(s,cfg.glass);
    s->show_lunar=cfg.show_lunar;
    if(!s->location_override) s->plan.place=cfg.plan.place;
    if(starting) {
        s->plan.timer=cfg.plan.timer;
        if(!s->alarm_override) s->plan.alarm=cfg.plan.alarm;
    }
    if(resized) g_ptr_array_set_size(s->views,0);
    sync_outputs(s);
    if(starting) {
        if(!s->views->len) g_printerr("No supported desktop surfaces. Waiting for an output.\n");
        refresh_theme(s);
        arm_tick(s);
    }
    redraw(s);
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
        else {
            s->enabled=TRUE;
            g_ptr_array_add(s->views,make_window(s,NULL));
            refresh_theme(s);
            arm_tick(s);
        }
        return;
    }
    if(!s->monitors) {
        g_application_hold(G_APPLICATION(app));
        s->monitors=gdk_display_get_monitors(gdk_display_get_default());
        g_signal_connect(s->monitors,"items-changed",G_CALLBACK(monitors_changed),s);
        monitors_changed(s->monitors,0,0,g_list_model_get_n_items(s->monitors),s);
        /* GIO can poll a single file when inotify instances are exhausted.
         * Directory monitoring has no such fallback. */
        g_autoptr(GFile) config=g_file_new_for_path(s->config_file);
        g_autoptr(GError) error=NULL;
        s->config_monitor=g_file_monitor_file(config,G_FILE_MONITOR_NONE,NULL,&error);
        if(s->config_monitor) {
            g_signal_connect(s->config_monitor,"changed",G_CALLBACK(on_config),s);
        } else {
            g_printerr("Cannot watch desktop clock settings: %s\n",error->message);
        }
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
int main(int argc,char **argv) {
    Clock s={.plan=DEFAULT_PLAN,.theme=CLOCK_THEME_DEFAULT};
    const char *save_background=NULL;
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
        else if((!strcmp(a,"--background")||!strcmp(a,"--desktop-background"))&&i+1<argc) {
            const char *name=argv[++i];
            if(strcmp(name,"transparent")&&strcmp(name,"liquid-glass")) {
                fputs("Choose transparent or liquid-glass.\n",stderr);
                return 2;
            }
            if(!strcmp(a,"--desktop-background")) save_background=name;
            else { s.background_override=TRUE; s.glass=!strcmp(name,"liquid-glass"); }
        }
        else if(!strcmp(a,"--preview")&&i+1<argc) png=argv[++i];
        else if(!strcmp(a,"--alarm")&&i+1<argc&&parse_time(argv[++i],&s.plan.alarm.minute)) s.alarm_override=TRUE;
        else if(!strcmp(a,"--latitude")&&i+1<argc&&parse_number(argv[++i],-89.9,89.9,&s.plan.place.lat)) lat=TRUE;
        else if(!strcmp(a,"--longitude")&&i+1<argc&&parse_number(argv[++i],-180.,180.,&s.plan.place.lon)) lon=TRUE;
        else {
            fprintf(stderr,"Usage: %s [--desktop | --desktop-enable | --desktop-disable | --desktop-status | --desktop-background MODE | --fullscreen] [--background transparent|liquid-glass] [--lunar] [--alarm HH:MM] [--latitude N --longitude E] [--preview PNG | --self-test | --desktop-capabilities]\n",argv[0]);
            return !strcmp(a,"--help")?0:2;
        }
    }
    if(lat!=lon) { fputs("Provide both latitude and longitude.\n",stderr); return 2; }
    s.location_override=s.plan.place.set=lat&&lon;

    if(s.desktop&&s.fullscreen) { fputs("Desktop mode cannot use fullscreen.\n",stderr); return 2; }
    g_autofree char *config_dir=NULL;
    g_autofree char *config_file=NULL;
    if(save_background&&(argc!=3||s.background_override)) return 2;
    if((s.desktop&&!png&&!self)||enable>=0||status_only||save_background) {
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
    if(enable>=0||save_background) {
        g_autoptr(GError) error=NULL;
        const char *key=save_background?"Background":"Enabled";
        const char *value=save_background?save_background:(enable?"true":"false");
        if(!set_desktop_setting(config_file,key,value,&error)) {
            g_printerr("%s\n",error->message); return 1;
        }
        return 0;
    }
    if(self||png) {
        g_autoptr(GTimeZone) z=g_time_zone_new_identifier("Asia/Shanghai");
        g_autoptr(GDateTime) now=g_date_time_new(z,2026,12,16,8,5,0);
        char date[192]; date_text(now,date,sizeof date);
        if(self) {
            check_face(now);
            g_assert_cmpstr(date,==,"12月16日周三 · 丙午年冬月初八");
            g_assert_cmpint(solar_time(now,((Location){TRUE,31.2304,121.4737}),FALSE),>=,16*60+40);
            g_assert_cmpint(solar_time(now,((Location){TRUE,31.2304,121.4737}),FALSE),<=,17*60+15);
            g_assert_cmpint(solar_time(now,((Location){TRUE,89,0}),FALSE),==,-1);
            g_assert_cmpint(next_alarm(now,8*60+6,ONCE)-g_date_time_to_unix(now),==,60);
            g_assert_cmpint(next_alarm(now,8*60+5,ONCE)-g_date_time_to_unix(now),==,86400);
            int m; g_assert_true(parse_time("23:59",&m)); g_assert_cmpint(m,==,1439);
            g_assert_false(parse_time("24:00",&m)); g_assert_false(parse_time("12:60",&m));
            puts("PASS local date, lunar date, sunset, polar night, alarm rollover and time parsing");
        }
        if(png) {
            if(s.alarm_override) s.plan.alarm.due=next_alarm(now,s.plan.alarm.minute,ONCE);
            int width=s.desktop?460:1200, height=s.desktop?261:680;
            cairo_surface_t *image=cairo_image_surface_create(CAIRO_FORMAT_ARGB32,width,height);
            cairo_t *cr=cairo_create(image);
            draw(cr,width,height,&s,CONTROL_NONE,now,0);
            cairo_destroy(cr);
            cairo_status_t status=cairo_surface_write_to_png(image,png);
            cairo_surface_destroy(image); return status!=CAIRO_STATUS_SUCCESS;
        }
        return 0;
    }
    if(s.alarm_override) {
        g_autoptr(GDateTime) now=g_date_time_new_now_local();
        s.plan.alarm.due=next_alarm(now,s.plan.alarm.minute,ONCE);
    }
    /* The resident face is a single Cairo drawing area, usually redrawn once
     * a minute. Avoid a GPU renderer for it unless the session chose one. */
    if(s.desktop) g_setenv("GSK_RENDERER","cairo",FALSE);
    /* Zero is the default on both sides of GLib 2.74's flags rename. */
    g_autoptr(GtkApplication) app=gtk_application_new(
        s.desktop?"org.jwm.DesktopClock.Widget":"org.jwm.DesktopClock",(GApplicationFlags)0);
    s.app=app;
    s.views=g_ptr_array_new_with_free_func(destroy_view);
    g_signal_connect(app,"startup",G_CALLBACK(startup),&s);
    g_signal_connect(app,"activate",G_CALLBACK(activate),&s);
    int status=g_application_run(G_APPLICATION(app),1,argv);
    stop_chime(&s);
    if(s.tick_id) g_source_remove(s.tick_id);
    if(s.theme_id) g_source_remove(s.theme_id);
    if(s.layout_id) g_source_remove(s.layout_id);
    if(s.monitors) {
        g_signal_handlers_disconnect_by_data(s.monitors,&s);
        for(guint i=0;i<g_list_model_get_n_items(s.monitors);i++) {
            g_autoptr(GdkMonitor) m=g_list_model_get_item(s.monitors,i);
            g_signal_handlers_disconnect_by_data(m,&s);
        }
    }
    g_ptr_array_unref(s.views);
    g_clear_object(&s.config_monitor);
    return status;
}
