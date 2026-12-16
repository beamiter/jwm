#pragma once
#include <glib.h>

typedef struct { gboolean set; double lat,lon; } Location;
typedef struct { const char *name,*zone; double lat,lon; } City;
extern const City cities[];
const City *location_city(Location place);
gboolean location_valid(double lat,double lon);
gboolean parse_number(const char *text,double low,double high,double *out);
int solar_time(GDateTime *now,Location place,gboolean rise);

typedef enum { ONCE, DAILY, WEEKDAYS, WEEKENDS, REPEAT_COUNT } Repeat;
typedef struct { int minute; Repeat repeat; gint64 due; gboolean snoozed; } Alarm;
gint64 next_alarm(GDateTime *now,int minute,Repeat repeat);
void format_alarm(char *text,gsize size,gint64 due);
typedef struct { int seconds; gint64 end,paused; } Countdown;
#define TIMER_MAX 86399
typedef struct { Location place; Countdown timer; Alarm alarm; } ClockPlan;
#define DEFAULT_PLAN { .timer={.seconds=1500},.alarm={.minute=450} }

gint64 remaining_us(Countdown t,gint64 mono);
void timer_toggle(Countdown *t,gint64 mono);
void format_duration(char *out,gsize size,gint64 us);
typedef enum { NO_ALERT=0, TIMER_ALERT=1, ALARM_ALERT=2 } Alerts;
Alerts check_deadlines(ClockPlan *plan,GDateTime *now,gint64 mono);
