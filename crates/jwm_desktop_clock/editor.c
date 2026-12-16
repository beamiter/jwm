#include "clock.h"
#include <math.h>

struct ClockEditor {
    Clock *clock;
    ClockView *owner;
    GtkWindow *window;
    GtkCssProvider *style;
    GtkWidget *stack,*error;
    GtkWidget *city,*lat,*lon,*sun,*location_save;
    GtkWidget *duration[3],*timer_form,*timer_live,*remaining,*timer_status,*timer_start,*timer_pause,*timer_reset;
    GtkWidget *alarm[2],*repeat,*alarm_next,*alarm_off,*alarm_save,*alarm_alert;
    gboolean filling;
};
typedef ClockEditor Editor;

static GtkWidget *box(GtkOrientation orientation,int gap) {
    return gtk_box_new(orientation,gap);
}
static GtkWidget *add(GtkWidget *parent,GtkWidget *child) {
    gtk_box_append(GTK_BOX(parent),child);
    return child;
}
static GtkWidget *styled(GtkWidget *widget,const char *name) {
    gtk_widget_add_css_class(widget,name);
    return widget;
}
static GtkWidget *label(GtkWidget *parent,const char *text,const char *style) {
    GtkWidget *out=add(parent,gtk_label_new(text));
    if(style) styled(out,style);
    return out;
}
static GtkWidget *button(GtkWidget *parent,const char *text,GCallback cb,Editor *e) {
    GtkWidget *out=add(parent,gtk_button_new_with_label(text));
    g_signal_connect(out,"clicked",cb,e);
    return out;
}
static GtkWidget *row(GtkWidget *parent) {
    GtkWidget *out=add(parent,box(GTK_ORIENTATION_HORIZONTAL,10));
    gtk_box_set_homogeneous(GTK_BOX(out),TRUE);
    return out;
}
static GtkWidget *page(Editor *e,const char *name,const char *title) {
    GtkWidget *v=box(GTK_ORIENTATION_VERTICAL,14);
    gtk_stack_add_titled(GTK_STACK(e->stack),v,name,title);
    return v;
}
static void close_panel(GtkButton *b,Editor *e) {
    (void)b;
    editor_close(e->clock);
}
static gboolean on_close(GtkWindow *w,Editor *e) {
    (void)w;
    editor_close(e->clock);
    return TRUE;
}
static gboolean on_key(GtkEventControllerKey *keys,guint key,guint code,GdkModifierType mods,Editor *e) {
    (void)keys;(void)code;(void)mods;
    if(key!=GDK_KEY_Escape) return FALSE;
    editor_close(e->clock);
    return TRUE;
}
static gboolean save(Editor *e,ClockPlan plan,PlanChange change) {
    if(clock_commit(e->clock,plan,change)) return TRUE;
    gtk_label_set_text(GTK_LABEL(e->error),e->clock->notice);
    gtk_widget_set_visible(e->error,TRUE);
    return FALSE;
}

/* Location is always chosen explicitly. Changing the coordinates switches
 * the preview to the system zone unless they exactly match a preset. */
static Location location_fields(Editor *e) {
    Location p={0};
    p.set=parse_number(gtk_editable_get_text(GTK_EDITABLE(e->lat)),-89.9,89.9,&p.lat)&&
          parse_number(gtk_editable_get_text(GTK_EDITABLE(e->lon)),-180,180,&p.lon);
    return p;
}
static void show_sun(Editor *e) {
    Location place=location_fields(e);
    gtk_widget_set_sensitive(e->location_save,place.set);
    if(!place.set) {
        gtk_label_set_text(GTK_LABEL(e->sun),"选择城市，或输入纬度 ±89.9°、经度 ±180°");
        return;
    }
    g_autoptr(GDateTime) now=g_date_time_new_now_local();
    int rise=solar_time(now,place,TRUE),set=solar_time(now,place,FALSE);
    const City *city=location_city(place);
    char text[160];
    if(rise<0||set<0) g_strlcpy(text,"当地今天没有日出或日落",sizeof text);
    else g_snprintf(text,sizeof text,"日出  %02d:%02d      日落  %02d:%02d   ·   %s",
        rise/60,rise%60,set/60,set%60,city?"城市时间":"系统时间");
    gtk_label_set_text(GTK_LABEL(e->sun),text);
}
static void coords_changed(GtkEditable *entry,Editor *e) {
    (void)entry;
    if(e->filling) return;
    e->filling=TRUE;
    gtk_drop_down_set_selected(GTK_DROP_DOWN(e->city),0);
    e->filling=FALSE;
    show_sun(e);
}
static void fill_coords(Editor *e,Location p) {
    e->filling=TRUE;
    const City *city=location_city(p);
    gtk_drop_down_set_selected(GTK_DROP_DOWN(e->city),city?(guint)(city-cities)+1:0);
    char lat[G_ASCII_DTOSTR_BUF_SIZE],lon[G_ASCII_DTOSTR_BUF_SIZE];
    gtk_editable_set_text(GTK_EDITABLE(e->lat),p.set?g_ascii_formatd(lat,sizeof lat,"%.10g",p.lat):"");
    gtk_editable_set_text(GTK_EDITABLE(e->lon),p.set?g_ascii_formatd(lon,sizeof lon,"%.10g",p.lon):"");
    e->filling=FALSE;
    show_sun(e);
}
static void city_changed(GObject *obj,GParamSpec *pspec,Editor *e) {
    (void)pspec;
    if(e->filling) return;
    guint index=gtk_drop_down_get_selected(GTK_DROP_DOWN(obj));
    if(index==GTK_INVALID_LIST_POSITION) return;
    if(index==0) { fill_coords(e,(Location){0}); return; }
    const City *c=&cities[index-1];
    fill_coords(e,(Location){TRUE,c->lat,c->lon});
}
static void save_place(GtkButton *b,Editor *e) {
    ClockPlan plan=e->clock->plan;
    if(GTK_WIDGET(b)==e->location_save) {
        plan.place=location_fields(e);
        if(!plan.place.set) return;
    } else plan.place=(Location){0};
    if(save(e,plan,SAVE_LOCATION)) editor_close(e->clock);
}
static GtkWidget *coordinate(GtkWidget *parent,const char *name,const char *hint) {
    GtkWidget *v=add(parent,box(GTK_ORIENTATION_VERTICAL,6));
    GtkWidget *caption=label(v,name,"muted");
    gtk_label_set_xalign(GTK_LABEL(caption),0);
    GtkWidget *field=add(v,gtk_entry_new());
    gtk_entry_set_placeholder_text(GTK_ENTRY(field),hint);
    gtk_entry_set_max_length(GTK_ENTRY(field),24);
    gtk_editable_set_width_chars(GTK_EDITABLE(field),10);
    gtk_accessible_update_property(GTK_ACCESSIBLE(field),GTK_ACCESSIBLE_PROPERTY_LABEL,name,-1);
    return field;
}
static void location_page(Editor *e) {
    GtkWidget *v=page(e,"location","位置");
    GtkStringList *model=gtk_string_list_new(NULL);
    gtk_string_list_append(model,"选择城市或自定义坐标");
    for(const City *c=cities;c->name;c++) gtk_string_list_append(model,c->name);
    e->city=add(v,gtk_drop_down_new(G_LIST_MODEL(model),NULL));
    gtk_drop_down_set_enable_search(GTK_DROP_DOWN(e->city),TRUE);
    GtkWidget *coords=row(v);
    e->lat=coordinate(coords,"纬度 · 北正南负","-89.9 ～ 89.9");
    e->lon=coordinate(coords,"经度 · 东正西负","-180 ～ 180");
    e->sun=label(v,"","summary");
    GtkWidget *actions=row(v);
    button(actions,"清除位置",G_CALLBACK(save_place),e);
    e->location_save=styled(button(actions,"保存位置",G_CALLBACK(save_place),e),"primary");
    g_signal_connect(e->city,"notify::selected",G_CALLBACK(city_changed),e);
    g_signal_connect(e->lat,"changed",G_CALLBACK(coords_changed),e);
    g_signal_connect(e->lon,"changed",G_CALLBACK(coords_changed),e);
    fill_coords(e,e->clock->plan.place);
}

static gboolean two_digits(GtkSpinButton *spin,gpointer unused) {
    (void)unused;
    char buf[12];
    g_snprintf(buf,sizeof buf,"%02d",gtk_spin_button_get_value_as_int(spin));
    if(strcmp(gtk_editable_get_text(GTK_EDITABLE(spin)),buf)!=0) {
        /* A replacement passes through empty text. Do not lose the click
         * that moved focus to Save while the number is being padded. */
        g_object_freeze_notify(G_OBJECT(spin));
        gtk_editable_set_text(GTK_EDITABLE(spin),buf);
        g_object_thaw_notify(G_OBJECT(spin));
    }
    return TRUE;
}
static void time_fields(GtkWidget *parent,GtkWidget **fields,int count) {
    const char *units[]={"小时","分钟","秒"};
    GtkWidget *digits=row(parent);
    for(int i=0;i<count;i++) {
        GtkWidget *v=add(digits,box(GTK_ORIENTATION_VERTICAL,4));
        GtkWidget *spin=gtk_spin_button_new_with_range(0,i?59:23,1);
        fields[i]=styled(add(v,spin),"digits");
        gtk_orientable_set_orientation(GTK_ORIENTABLE(spin),GTK_ORIENTATION_VERTICAL);
        gtk_editable_set_alignment(GTK_EDITABLE(spin),.5);
        gtk_editable_set_width_chars(GTK_EDITABLE(spin),2);
        gtk_spin_button_set_wrap(GTK_SPIN_BUTTON(spin),TRUE);
        gtk_spin_button_set_update_policy(GTK_SPIN_BUTTON(spin),GTK_UPDATE_IF_VALID);
        g_signal_connect(spin,"output",G_CALLBACK(two_digits),NULL);
        two_digits(GTK_SPIN_BUTTON(spin),NULL);
        gtk_accessible_update_property(GTK_ACCESSIBLE(spin),GTK_ACCESSIBLE_PROPERTY_LABEL,units[i],-1);
        label(v,units[i],"muted");
    }
}
/* Spin adjustments only commit typed digits on blur. Read the current
 * text so a valid edit immediately enables the action and updates preview. */
static int read_time(GtkWidget **fields,int count) {
    int total=0;
    for(int i=0;i<count;i++) {
        const char *text=gtk_editable_get_text(GTK_EDITABLE(fields[i]));
        if(!*text||strlen(text)>2||strspn(text,"0123456789")!=strlen(text)) return -1;
        int part=atoi(text);
        if(part>(i?59:23)) return -1;
        total=total*60+part;
    }
    return total;
}
static void set_duration(Editor *e,int seconds) {
    int parts[]={seconds/3600,seconds/60%60,seconds%60};
    for(int i=0;i<3;i++) gtk_spin_button_set_value(GTK_SPIN_BUTTON(e->duration[i]),parts[i]);
}
static void duration_changed(Editor *e) {
    gtk_widget_set_sensitive(e->timer_start,read_time(e->duration,3)>0);
}
static void preset(GtkButton *b,Editor *e) {
    set_duration(e,GPOINTER_TO_INT(g_object_get_data(G_OBJECT(b),"seconds")));
}
static void start_timer(GtkButton *b,Editor *e) {
    (void)b;
    int seconds=read_time(e->duration,3);
    if(seconds<=0) return;
    ClockPlan plan=e->clock->plan;
    plan.timer=(Countdown){.seconds=seconds};
    timer_toggle(&plan.timer,g_get_monotonic_time());
    if(save(e,plan,SAVE_TIMER)) editor_close(e->clock);
}
static void manage_timer(GtkButton *b,Editor *e) {
    ClockPlan plan=e->clock->plan;
    if((e->clock->alerts&TIMER_ALERT)&&GTK_WIDGET(b)==e->timer_reset) {
        clock_dismiss(e->clock,TIMER_ALERT);
        return;
    }
    if(GTK_WIDGET(b)==e->timer_pause) timer_toggle(&plan.timer,g_get_monotonic_time());
    else {
        plan.timer.end=plan.timer.paused=0;
        set_duration(e,plan.timer.seconds);
    }
    save(e,plan,SAVE_TIMER);
}
static void timer_page(Editor *e) {
    GtkWidget *v=page(e,"timer","倒计时");
    e->timer_form=add(v,box(GTK_ORIENTATION_VERTICAL,14));
    time_fields(e->timer_form,e->duration,3);
    GtkWidget *presets=row(e->timer_form);
    const int minutes[]={1,5,15,25,45};
    for(guint i=0;i<G_N_ELEMENTS(minutes);i++) {
        char name[18];
        g_snprintf(name,sizeof name,"%d 分",minutes[i]);
        GtkWidget *b=styled(button(presets,name,G_CALLBACK(preset),e),"preset");
        g_object_set_data(G_OBJECT(b),"seconds",GINT_TO_POINTER(minutes[i]*60));
    }
    e->timer_start=styled(button(e->timer_form,"开始倒计时",G_CALLBACK(start_timer),e),"primary");
    for(int i=0;i<3;i++) g_signal_connect_swapped(e->duration[i],"notify::text",G_CALLBACK(duration_changed),e);
    set_duration(e,e->clock->plan.timer.seconds);
    e->timer_live=add(v,box(GTK_ORIENTATION_VERTICAL,16));
    e->timer_status=label(e->timer_live,"","muted");
    e->remaining=label(e->timer_live,"","remaining");
    GtkWidget *actions=row(e->timer_live);
    e->timer_reset=button(actions,"重置",G_CALLBACK(manage_timer),e);
    e->timer_pause=styled(button(actions,"暂停",G_CALLBACK(manage_timer),e),"primary");
}
static Alarm alarm_fields(Editor *e) {
    Alarm a={.minute=read_time(e->alarm,2),
        .repeat=gtk_drop_down_get_selected(GTK_DROP_DOWN(e->repeat))};
    if(a.minute<0) return a;
    g_autoptr(GDateTime) now=g_date_time_new_now_local();
    a.due=next_alarm(now,a.minute,a.repeat);
    return a;
}
static void alarm_preview(Editor *e) {
    Alarm a=alarm_fields(e);
    gtk_widget_set_sensitive(e->alarm_save,a.due>0);
    if(!a.due) {
        gtk_label_set_text(GTK_LABEL(e->alarm_next),"请输入 00:00 到 23:59 之间的时间");
        return;
    }
    g_autoptr(GDateTime) when=g_date_time_new_from_unix_local(a.due);
    g_autofree char *date=g_date_time_format(when,"%m月%d日  %H:%M");
    gboolean snooze=e->clock->plan.alarm.snoozed;
    g_autofree char *preview=g_strdup_printf("%s  %s",snooze?"重新设置后响铃":"下次响铃",date);
    gtk_label_set_text(GTK_LABEL(e->alarm_next),preview);
}
static void apply_alarm(GtkButton *b,Editor *e) {
    ClockPlan plan=e->clock->plan;
    if(GTK_WIDGET(b)==e->alarm_off) {
        plan.alarm.due=0;
        plan.alarm.snoozed=FALSE;
    } else {
        plan.alarm=alarm_fields(e);
        if(!plan.alarm.due) return;
    }
    if(save(e,plan,SAVE_ALARM)) editor_close(e->clock);
}
static void snooze(GtkButton *b,Editor *e) {
    (void)b;
    clock_snooze(e->clock);
    if(!(e->clock->alerts&ALARM_ALERT)) editor_close(e->clock);
}
static void dismiss(GtkButton *b,Editor *e) {
    (void)b;
    clock_dismiss(e->clock,ALARM_ALERT);
    editor_close(e->clock);
}
static void alarm_page(Editor *e) {
    GtkWidget *v=page(e,"alarm","闹钟");
    e->alarm_alert=row(v);
    button(e->alarm_alert,"知道了",G_CALLBACK(dismiss),e);
    styled(button(e->alarm_alert,"稍后 5 分钟",G_CALLBACK(snooze),e),"primary");
    time_fields(v,e->alarm,2);
    Alarm a=e->clock->plan.alarm;
    gtk_spin_button_set_value(GTK_SPIN_BUTTON(e->alarm[0]),a.minute/60);
    gtk_spin_button_set_value(GTK_SPIN_BUTTON(e->alarm[1]),a.minute%60);
    const char *options[]={"仅一次","每天","周一至周五","周六、周日",NULL};
    GtkWidget *line=add(v,box(GTK_ORIENTATION_HORIZONTAL,12));
    label(line,"重复","muted");
    e->repeat=add(line,gtk_drop_down_new_from_strings(options));
    gtk_widget_set_hexpand(e->repeat,TRUE);
    gtk_drop_down_set_selected(GTK_DROP_DOWN(e->repeat),a.repeat);
    e->alarm_next=label(v,"","summary");
    GtkWidget *actions=row(v);
    e->alarm_off=button(actions,"关闭闹钟",G_CALLBACK(apply_alarm),e);
    e->alarm_save=styled(button(actions,"开启闹钟",G_CALLBACK(apply_alarm),e),"primary");
    for(int i=0;i<2;i++) g_signal_connect_swapped(e->alarm[i],"notify::text",G_CALLBACK(alarm_preview),e);
    g_signal_connect_swapped(e->repeat,"notify::selected",G_CALLBACK(alarm_preview),e);
}
void editor_sync(Clock *s) {
    Editor *e=s->editor;
    if(!e) return;
    Countdown t=s->plan.timer;
    gboolean finished=(s->alerts&TIMER_ALERT)!=0;
    gboolean live=t.end||t.paused||finished;
    gtk_widget_set_visible(e->timer_form,!live);
    gtk_widget_set_visible(e->timer_live,live);
    if(live) {
        char left[24];
        format_duration(left,sizeof left,finished?0:remaining_us(t,g_get_monotonic_time()));
        gtk_label_set_text(GTK_LABEL(e->remaining),left);
        gtk_label_set_text(GTK_LABEL(e->timer_status),finished?"倒计时结束":t.paused?"已暂停":"剩余时间");
        gtk_button_set_label(GTK_BUTTON(e->timer_reset),finished?"知道了":"重置");
        gtk_button_set_label(GTK_BUTTON(e->timer_pause),finished?"再来一次":t.paused?"继续":"暂停");
    }
    gboolean armed=s->plan.alarm.due!=0;
    gtk_widget_set_sensitive(e->alarm_off,armed);
    gtk_button_set_label(GTK_BUTTON(e->alarm_save),armed?"保存更改":"开启闹钟");
    gtk_widget_set_visible(e->alarm_alert,(s->alerts&ALARM_ALERT)!=0);
    alarm_preview(e);
}
void editor_style(Clock *s) {
    Editor *e=s->editor;
    if(!e) return;
    ClockTheme theme=s->theme;
    theme.surface.alpha=1;
    g_autofree char *bg=gdk_rgba_to_string(&theme.surface);
    g_autofree char *fg=gdk_rgba_to_string(&theme.text);
    g_autofree char *muted=gdk_rgba_to_string(&theme.muted);
    g_autofree char *accent=gdk_rgba_to_string(&theme.accent);
    g_autofree char *css=g_strdup_printf(
        ".clock-editor { background: %s; color: %s; font-size: 14px; }"
        ".clock-editor .pad { padding: 16px 22px 22px; }"
        ".clock-editor .heading { font-size: 19px; font-weight: 700; }"
        ".clock-editor .muted { color: %s; font-size: 13px; }"
        ".clock-editor .summary { font-size: 13px; padding: 12px 5px; border-radius: 12px; background: alpha(%s,.09); }"
        ".clock-editor button,.clock-editor entry,.clock-editor spinbutton { background: alpha(%s,.07);"
        " color: %s; min-height: 34px; padding: 2px 10px; border-radius: 12px; border: 1px solid transparent;"
        " box-shadow: none; text-shadow: none; font-weight: 600; }"
        ".clock-editor button:hover { background: alpha(%s,.18); }"
        ".clock-editor button:disabled { opacity: .48; }"
        ".clock-editor button.primary,.clock-editor button:checked { background: %s; color: white; }"
        ".clock-editor button.primary:hover { background: shade(%s,.9); }"
        ".clock-editor stackswitcher { border-spacing: 6px; }"
        ".clock-editor button.preset { padding: 0 3px; font-size: 13px; }"
        ".clock-editor button.close { border-radius: 18px; padding: 0; min-width: 34px; }"
        ".clock-editor spinbutton { padding: 0; border-radius: 16px; }"
        ".clock-editor spinbutton button { min-height: 25px; background: transparent; }"
        ".clock-editor spinbutton text { padding: 3px 0; font-size: 28px; font-weight: 600;"
        " background: transparent; color: inherit; border: none; box-shadow: none; }"
        ".clock-editor spinbutton text:focus { background: alpha(currentColor,.08); }"
        ".clock-editor .remaining { font-size: 50px; font-weight: 600; padding: 16px 0; }"
        ".clock-editor .error { color: #dc4545; }",
        bg,fg,muted,accent,fg,fg,accent,accent,accent);
#if GTK_CHECK_VERSION(4,12,0)
    gtk_css_provider_load_from_string(e->style,css);
#else
    gtk_css_provider_load_from_data(e->style,css,-1);
#endif
}
void editor_close(Clock *s) {
    Editor *e=s->editor;
    if(!e) return;
    s->editor=NULL;
    gtk_style_context_remove_provider_for_display(gdk_display_get_default(),GTK_STYLE_PROVIDER(e->style));
    g_object_unref(e->style);
    gtk_window_destroy(e->window);
    g_free(e);
}
void editor_detach(ClockView *view) {
    Clock *s=view->clock;
    if(s->editor&&s->editor->owner==view) editor_close(s);
}
void editor_open(ClockView *view,ClockControl control) {
    Clock *s=view->clock;
    Editor *e=s->editor;
    if(!e) {
        e=g_new0(Editor,1);
        e->clock=s;
        e->window=GTK_WINDOW(gtk_application_window_new(s->app));
        gtk_window_set_title(e->window,"时钟设置");
        gtk_window_set_decorated(e->window,FALSE);
        gtk_window_set_resizable(e->window,FALSE);

        gtk_widget_add_css_class(GTK_WIDGET(e->window),"clock-editor");
        e->style=gtk_css_provider_new();
        gtk_style_context_add_provider_for_display(gdk_display_get_default(),
            GTK_STYLE_PROVIDER(e->style),GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
        g_signal_connect(e->window,"close-request",G_CALLBACK(on_close),e);
        GtkEventController *keys=gtk_event_controller_key_new();
        g_signal_connect(keys,"key-pressed",G_CALLBACK(on_key),e);
        gtk_widget_add_controller(GTK_WIDGET(e->window),keys);
        GtkWidget *v=styled(box(GTK_ORIENTATION_VERTICAL,16),"pad");
        gtk_widget_set_size_request(v,398,-1);
        gtk_window_set_child(e->window,v);
        GtkWidget *handle=add(v,gtk_window_handle_new());
        GtkWidget *head=box(GTK_ORIENTATION_HORIZONTAL,10);
        gtk_window_handle_set_child(GTK_WINDOW_HANDLE(handle),head);
        GtkWidget *title=label(head,"时钟设置","heading");
        gtk_label_set_xalign(GTK_LABEL(title),0);
        gtk_widget_set_hexpand(title,TRUE);
        GtkWidget *close=styled(add(head,gtk_button_new_from_icon_name("window-close-symbolic")),"close");
        gtk_widget_set_tooltip_text(close,"关闭");
        g_signal_connect(close,"clicked",G_CALLBACK(close_panel),e);
        GtkWidget *tabs=add(v,gtk_stack_switcher_new());
        gtk_box_layout_set_homogeneous(GTK_BOX_LAYOUT(gtk_widget_get_layout_manager(tabs)),TRUE);
        e->stack=add(v,gtk_stack_new());
        gtk_stack_set_vhomogeneous(GTK_STACK(e->stack),FALSE);
        location_page(e);
        timer_page(e);
        alarm_page(e);
        gtk_stack_switcher_set_stack(GTK_STACK_SWITCHER(tabs),GTK_STACK(e->stack));
        e->error=label(v,"","error");
        gtk_widget_set_visible(e->error,FALSE);
        s->editor=e;
        editor_style(s);
    }
    if(e->owner!=view) {
        if(e->owner) gtk_widget_set_visible(GTK_WIDGET(e->window),FALSE);
        e->owner=view;
        if(!s->desktop) gtk_window_set_transient_for(e->window,view->window);
    }
    gtk_stack_set_visible_child_name(GTK_STACK(e->stack),control==CONTROL_TIMER?"timer":
                                    control==CONTROL_ALARM?"alarm":"location");
    editor_sync(s);
    if(s->desktop&&!gtk_widget_get_visible(GTK_WIDGET(e->window))) position_editor(e->window,view->window,&view->output);
    gtk_window_present(e->window);
}
