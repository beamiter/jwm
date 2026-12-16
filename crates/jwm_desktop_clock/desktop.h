#pragma once
#include <gtk/gtk.h>

typedef struct {
    gboolean enabled, show_lunar, has_sunset;
    double latitude,longitude;
    int width, top, right;
} DesktopConfig;
DesktopConfig desktop_config(const char *path);
gboolean set_desktop_enabled(const char *path,gboolean enabled,GError **error);
gboolean desktop_prepare(GtkWindow *window,const DesktopConfig *config);
void desktop_present(GtkWindow *window);
