#include "schedule.h"
#include <math.h>

/* City centres, rounded for solar estimates. Matching coordinates keeps
 * legacy Latitude/Longitude files usable without storing a second city ID. */
#define CN(name,lat,lon) {name,"Asia/Shanghai",lat,lon}
const City cities[]={
    CN("北京  Beijing",39.9042,116.4074), CN("上海  Shanghai",31.2304,121.4737),
    CN("广州  Guangzhou",23.1291,113.2644), CN("深圳  Shenzhen",22.5431,114.0579),
    CN("杭州  Hangzhou",30.2741,120.1551), CN("南京  Nanjing",32.0603,118.7969),
    CN("成都  Chengdu",30.5728,104.0668), CN("重庆  Chongqing",29.5630,106.5516),
    CN("武汉  Wuhan",30.5928,114.3055), CN("西安  Xian",34.3416,108.9398),
    CN("苏州  Suzhou",31.2989,120.5853), CN("天津  Tianjin",39.0842,117.2010),
    CN("合肥  Hefei",31.8206,117.2272), CN("长沙  Changsha",28.2282,112.9388),
    CN("郑州  Zhengzhou",34.7466,113.6254), CN("青岛  Qingdao",36.0671,120.3826),
    CN("济南  Jinan",36.6512,117.1201), CN("厦门  Xiamen",24.4798,118.0894),
    CN("福州  Fuzhou",26.0745,119.2965), CN("宁波  Ningbo",29.8683,121.5440),
    CN("东莞  Dongguan",23.0207,113.7518), CN("佛山  Foshan",23.0215,113.1214),
    CN("珠海  Zhuhai",22.2710,113.5767), CN("无锡  Wuxi",31.4912,120.3119),
    CN("大连  Dalian",38.9140,121.6147), CN("沈阳  Shenyang",41.8057,123.4315),
    CN("哈尔滨  Harbin",45.8038,126.5350), CN("长春  Changchun",43.8171,125.3235),
    CN("石家庄  Shijiazhuang",38.0428,114.5149), CN("太原  Taiyuan",37.8706,112.5489),
    CN("南昌  Nanchang",28.6820,115.8579), CN("南宁  Nanning",22.8170,108.3665),
    CN("昆明  Kunming",25.0389,102.7183), CN("贵阳  Guiyang",26.6470,106.6302),
    CN("海口  Haikou",20.0440,110.1999), CN("三亚  Sanya",18.2528,109.5119),
    CN("兰州  Lanzhou",36.0611,103.8343), CN("西宁  Xining",36.6171,101.7782),
    CN("乌鲁木齐  Urumqi",43.8256,87.6168), CN("拉萨  Lhasa",29.6500,91.1000),
    CN("银川  Yinchuan",38.4872,106.2309), CN("呼和浩特  Hohhot",40.8426,111.7492),
    {"香港  Hong Kong","Asia/Hong_Kong",22.3193,114.1694},
    {"澳门  Macau","Asia/Macau",22.1987,113.5439},
    {"台北  Taipei","Asia/Taipei",25.0330,121.5654},
    {"新加坡  Singapore","Asia/Singapore",1.3521,103.8198},
    {"东京  Tokyo","Asia/Tokyo",35.6762,139.6503},
    {"首尔  Seoul","Asia/Seoul",37.5665,126.9780},
    {"伦敦  London","Europe/London",51.5074,-.1278},
    {"巴黎  Paris","Europe/Paris",48.8566,2.3522},
    {"柏林  Berlin","Europe/Berlin",52.5200,13.4050},
    {"纽约  New York","America/New_York",40.7128,-74.0060},
    {"旧金山  San Francisco","America/Los_Angeles",37.7749,-122.4194},
    {"洛杉矶  Los Angeles","America/Los_Angeles",34.0522,-118.2437},
    {"西雅图  Seattle","America/Los_Angeles",47.6062,-122.3321},
    {"悉尼  Sydney","Australia/Sydney",-33.8688,151.2093},
    {NULL,NULL,0,0}
};
const City *location_city(Location place) {
    if(place.set) for(const City *c=cities;c->name;c++)
        if(fabs(place.lat-c->lat)<.000001 && fabs(place.lon-c->lon)<.000001) return c;
    return NULL;
}
gboolean location_valid(double lat,double lon) {
    return isfinite(lat)&&isfinite(lon)&&fabs(lat)<=89.9&&fabs(lon)<=180;
}
gboolean parse_number(const char *p,double lo,double hi,double *number) {
    char *end; double n=g_ascii_strtod(p,&end);
    if(end==p||*end||!isfinite(n)||n<lo||n>hi) return FALSE;
    *number=n; return TRUE;
}
static double deg(double x) { return x*180./G_PI; }
static double rad(double x) { return x*G_PI/180.; }
/* Approximate sunrise and sunset, using the local calendar date and UTC offset at noon. */
int solar_time(GDateTime *instant,Location place,gboolean rise) {
    if(!place.set||!location_valid(place.lat,place.lon)) return -1;
    double lat=place.lat,lon=place.lon;
    const City *city=location_city(place);
    g_autoptr(GTimeZone) zone=city?g_time_zone_new_identifier(city->zone):NULL;
    g_autoptr(GDateTime) now=zone?g_date_time_to_timezone(instant,zone):g_date_time_ref(instant);
    if(!now) return -1;
    double t=2*G_PI/365.*(g_date_time_get_day_of_year(now)-1);
    double eq=229.18*(.000075+.001868*cos(t)-.032077*sin(t)-.014615*cos(2*t)-.040849*sin(2*t));
    double dec=.006918-.399912*cos(t)+.070257*sin(t)-.006758*cos(2*t)+.000907*sin(2*t)
        -.002697*cos(3*t)+.00148*sin(3*t);
    double arg=(cos(rad(90.833))-sin(rad(lat))*sin(dec))/(cos(rad(lat))*cos(dec));
    if(arg < -1 || arg > 1) return -1;
    g_autoptr(GDateTime) noon=g_date_time_new(g_date_time_get_timezone(now),
        g_date_time_get_year(now),g_date_time_get_month(now),g_date_time_get_day_of_month(now),12,0,0);
    if(!noon) return -1;
    double local=720-4*lon-eq+(rise?-4:4)*deg(acos(arg))+g_date_time_get_utc_offset(noon)/(60.*G_TIME_SPAN_SECOND);
    return ((int)lround(local)%1440+1440)%1440;
}
gint64 next_alarm(GDateTime *now,int minute,Repeat repeat) {
    for(int day=0;day<8;day++) {
        g_autoptr(GDateTime) date=g_date_time_add_days(now,day);
        if(!date) continue;
        int weekday=g_date_time_get_day_of_week(date);
        if((repeat==WEEKDAYS&&weekday>5)||(repeat==WEEKENDS&&weekday<=5)) continue;
        g_autoptr(GDateTime) alarm=g_date_time_new(g_date_time_get_timezone(now),
            g_date_time_get_year(date),g_date_time_get_month(date),g_date_time_get_day_of_month(date),
            minute/60,minute%60,0);
        if(alarm && g_date_time_compare(alarm,now)>0) return g_date_time_to_unix(alarm);
    }
    return 0;
}
void format_alarm(char *text,gsize size,gint64 due) {
    g_autoptr(GDateTime) dt=g_date_time_new_from_unix_local(due);
    if(!dt) { g_strlcpy(text,"设置闹钟",size); return; }
    g_snprintf(text,size,"%02d:%02d",g_date_time_get_hour(dt),g_date_time_get_minute(dt));
}

gint64 remaining_us(Countdown t,gint64 mono) {
    if(t.end) return MAX(0,t.end-mono);
    return t.paused?t.paused:t.seconds*G_TIME_SPAN_SECOND;
}
void timer_toggle(Countdown *t,gint64 mono) {
    gint64 left=remaining_us(*t,mono);
    if(t->end) {
        t->paused=left;
        t->end=0;
    } else {
        t->end=mono+left;
        t->paused=0;
    }
}
void format_duration(char *out,gsize size,gint64 us) {
    int sec=(int)((us+G_TIME_SPAN_SECOND-1)/G_TIME_SPAN_SECOND);
    if(sec>=3600) g_snprintf(out,size,"%d:%02d:%02d",sec/3600,sec/60%60,sec%60);
    else g_snprintf(out,size,"%02d:%02d",sec/60,sec%60);
}
Alerts check_deadlines(ClockPlan *plan,GDateTime *now,gint64 mono) {
    Alerts alerts=NO_ALERT;
    if(plan->timer.end && mono>=plan->timer.end) {
        plan->timer.end=0;
        alerts|=TIMER_ALERT;
    }
    Alarm *a=&plan->alarm;
    if(a->due && g_date_time_to_unix(now)>=a->due) {
        a->snoozed=FALSE;
        a->due=a->repeat==ONCE?0:next_alarm(now,a->minute,a->repeat);
        alerts|=ALARM_ALERT;
    }
    return alerts;
}
