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
    char identity[160];
} DesktopOutput;
GPtrArray *desktop_outputs(GdkDisplay *display);
gboolean desktop_prepare(GtkWindow *window,const DesktopConfig *config,const DesktopOutput *output);
void desktop_present(GtkWindow *window);
void position_editor(GtkWindow *editor,GtkWindow *owner,const DesktopOutput *output);
void desktop_background(GtkWindow *window,gboolean glass);

/* Per-output offsets are measured in logical pixels from top and right. */
void desktop_clamp_position(const DesktopOutput *output,int width,int height,int *top,int *right);
void desktop_load_position(const char *path,const DesktopOutput *output,int *top,int *right);
gboolean desktop_save_position(const char *path,const DesktopOutput *output,int top,int right,GError **error);
void desktop_position(GtkWindow *window,const DesktopOutput *output,int top,int right);
gboolean desktop_pointer_position(GtkWindow *window,const DesktopOutput *output,double *x,double *y);
