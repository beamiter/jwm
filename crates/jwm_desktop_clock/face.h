#pragma once
#include "theme.h"

typedef enum { CONTROL_NONE, CONTROL_LOCATION, CONTROL_TIMER, CONTROL_ALARM, CONTROL_QUICK } ClockControl;
typedef struct {
    const ClockTheme *theme;
    gboolean glass, armed, paused;
    const char *date, *time, *sunset, *alarm, *timer, *notice;
    double remaining;
    ClockControl hover;
} ClockFace;

void draw_face(cairo_t *cr,int width,int height,const ClockFace *face);
ClockControl face_hit(int width,int height,double x,double y);
