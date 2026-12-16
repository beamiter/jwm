#include "desktop.h"
#include <glib/gstdio.h>
#include <math.h>

/* Synthetic wall and monotonic clocks keep these tests independent of the
 * machine's zone, audio service, display and active desktop preferences. */
static void check_schedule(void) {
    g_autoptr(GDateTime) fri=g_date_time_new_utc(2026,12,18,10,30,0);
    gint64 now=g_date_time_to_unix(fri);
    g_assert_cmpint(next_alarm(fri,631,ONCE),==,now+60);
    g_assert_cmpint(next_alarm(fri,630,WEEKDAYS),==,now+3*86400);
    g_assert_cmpint(next_alarm(fri,630,WEEKENDS),==,now+86400);
    g_assert_cmpint(next_alarm(fri,631,DAILY),==,now+60);
    ClockPlan plan=DEFAULT_PLAN;
    plan.timer.seconds=8;
    gint64 second=G_TIME_SPAN_SECOND;
    timer_toggle(&plan.timer,second);
    timer_toggle(&plan.timer,second*3+100);
    g_assert_cmpint(remaining_us(plan.timer,second*100),==,second*6-100);
    timer_toggle(&plan.timer,second*100);
    plan.alarm=(Alarm){.minute=630,.repeat=WEEKDAYS,.due=now,.snoozed=TRUE};
    g_assert_cmpint(check_deadlines(&plan,fri,second*106-100),==,TIMER_ALERT|ALARM_ALERT);
    g_assert_false(plan.alarm.snoozed);
    g_assert_cmpint(plan.alarm.due,==,now+3*86400);
    g_assert_cmpint(check_deadlines(&plan,fri,second*109),==,NO_ALERT);
    plan.alarm=(Alarm){.minute=630,.repeat=ONCE,.due=now};
    g_assert_cmpint(check_deadlines(&plan,fri,0),==,ALARM_ALERT);
    g_assert_cmpint(plan.alarm.due,==,0);
    char text[32];
    format_duration(text,sizeof text,1);
    g_assert_cmpstr(text,==,"00:01");
    format_duration(text,sizeof text,TIMER_MAX*second);
    g_assert_cmpstr(text,==,"23:59:59");
    g_assert_false(location_valid(NAN,0));
    g_assert_false(location_valid(0,181));
    Location city={TRUE,31.2304,121.4737};
    g_assert_nonnull(location_city(city));
    int sunrise=solar_time(fri,city,TRUE),sunset=solar_time(fri,city,FALSE);
    g_assert_true(sunrise>6*60&&sunrise<7*60);
    g_assert_true(sunset>16*60+30&&sunset<17*60+15);
    g_assert_cmpint(solar_time(fri,(Location){TRUE,89,0},TRUE),==,-1);
}

static void check_persistence(void) {
    g_autofree char *dir=g_dir_make_tmp("clock-test-XXXXXX",NULL);
    g_assert_nonnull(dir);
    g_autofree char *path=g_build_filename(dir,"clock.ini",NULL);
    g_assert_true(g_file_set_contents(path,"[Desktop]\nBackground=liquid-glass\nWidth=575\n",-1,NULL));
    ClockPlan plan=DEFAULT_PLAN;
    plan.place=(Location){TRUE,31.2304,121.4737};
    plan.timer=(Countdown){.seconds=600,.paused=12345678};
    plan.alarm=(Alarm){.minute=475,.repeat=DAILY,.due=g_get_real_time()/G_TIME_SPAN_SECOND+300,.snoozed=TRUE};
    g_assert_true(save_plan(path,&plan,SAVE_LOCATION|SAVE_TIMER|SAVE_ALARM,NULL));
    DesktopConfig cfg=desktop_config(path);
    g_assert_true(cfg.glass&&cfg.enabled&&cfg.plan.place.set&&cfg.width==575);
    g_assert_cmpint(cfg.plan.timer.paused,==,plan.timer.paused);
    g_assert_cmpint(cfg.plan.alarm.due,==,plan.alarm.due);
    g_assert_true(cfg.plan.alarm.snoozed);
    timer_toggle(&plan.timer,g_get_monotonic_time());
    g_assert_true(save_plan(path,&plan,SAVE_TIMER,NULL));
    cfg=desktop_config(path);
    g_assert_cmpint(llabs(cfg.plan.timer.end-plan.timer.end),<,100000);
    g_assert_cmpint(cfg.plan.timer.paused,==,0);
    g_assert_true(set_desktop_setting(path,"Enabled","false",NULL));
    g_assert_true(set_desktop_setting(path,"Enabled","true",NULL));
    cfg=desktop_config(path);
    g_assert_cmpint(cfg.plan.timer.seconds,==,600);
    g_assert_cmpint(cfg.plan.timer.end,==,0);
    g_assert_cmpint(cfg.plan.alarm.due,==,0);
    g_assert_cmpint(cfg.plan.alarm.minute,==,475);
    g_assert_cmpint(cfg.plan.alarm.repeat,==,DAILY);
    g_assert_true(cfg.plan.place.set);
    plan.place.set=FALSE;
    g_assert_true(save_plan(path,&plan,SAVE_LOCATION,NULL));
    g_assert_false(desktop_config(path).plan.place.set);
    g_assert_true(g_file_set_contents(path,"[Desktop]\nTimerSeconds=0\nAlarmDue=-1\nAlarmMinute=1440\n",-1,NULL));
    cfg=desktop_config(path);
    g_assert_cmpint(cfg.plan.timer.seconds,==,1500);
    g_assert_cmpint(cfg.plan.alarm.due,==,0);
    g_assert_cmpint(cfg.plan.alarm.minute,==,450);
    g_assert_cmpint(g_remove(path),==,0);
    g_assert_cmpint(g_rmdir(dir),==,0);
}
int main(void) {
    check_schedule();
    check_persistence();
    g_print("PASS city time, timer pause/resume, simultaneous alerts, recurrence and state restoration\n");
}
