#pragma once
#include "desktop.h"
#include "face.h"

typedef struct ClockEditor ClockEditor;
typedef struct {
    GtkApplication *app;
    GPtrArray *views;
    GListModel *monitors;
    DesktopConfig layout;
    guint layout_id;
    ClockEditor *editor;
    GFileMonitor *config_monitor;
    GSubprocess *sound;
    char *config_file;
    gboolean desktop,enabled,show_lunar,fullscreen;
    gboolean glass,background_override,theme_pending;
    gboolean alarm_override,location_override;
    ClockPlan plan;
    ClockTheme theme;
    Alerts alerts;
    guint tick_id,theme_id;
    char notice[100];
} Clock;

typedef struct {
    Clock *clock;
    GtkWindow *window;
    GtkWidget *canvas;
    ClockControl hover;
    DesktopOutput output;
    int top,right,drag_top,drag_right;
    double drag_x,drag_y,press_x,press_y;
    gboolean drag_armed,dragging,root_drag;
    GtkGesture *drag;
} ClockView;

void editor_open(ClockView *view,ClockControl control);
void editor_detach(ClockView *view);
void editor_sync(Clock *s);
void editor_close(Clock *s);
void editor_style(Clock *s);
gboolean clock_commit(Clock *s,ClockPlan plan,PlanChange change);
void clock_dismiss(Clock *s,Alerts alert);
void clock_snooze(Clock *s);
