#pragma once
#include <gtk/gtk.h>
#include "schedule.h"

typedef struct {
    gboolean enabled, show_lunar, glass;
    ClockPlan plan;
    int width, top, right;
} DesktopConfig;
DesktopConfig desktop_config(const char *path);
typedef enum { SAVE_LOCATION=1, SAVE_TIMER=2, SAVE_ALARM=4 } PlanChange;
gboolean save_plan(const char *path,const ClockPlan *plan,PlanChange change,GError **error);
gboolean set_desktop_setting(const char *path,const char *key,const char *value,GError **error);
typedef struct {
    GdkRectangle geometry;
    int scale;
    unsigned long randr_id;
    GdkMonitor *monitor;
} DesktopOutput;
GPtrArray *desktop_outputs(GdkDisplay *display);
gboolean desktop_prepare(GtkWindow *window,const DesktopConfig *config,const DesktopOutput *output);
void desktop_present(GtkWindow *window);
void position_editor(GtkWindow *editor,GtkWindow *owner,const DesktopOutput *output);
void desktop_background(GtkWindow *window,gboolean glass);
