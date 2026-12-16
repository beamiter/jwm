#pragma once
#include <gtk/gtk.h>

typedef struct {
    GdkRGBA surface, text, muted, accent;
    double radius;
    char font[1025];
} ClockTheme;

/* Shell Hub's Glass tokens when no JWM session is available. */
#define CLOCK_THEME_DEFAULT { \
    .surface={.94,.98,1,.64},.text={.086,.141,.22,1}, \
    .muted={.13,.18,.25,1},.accent={.08,.43,.94,1}, \
    .radius=26,.font="Sans 11" }

void clock_theme_request(GAsyncReadyCallback callback, gpointer data);
