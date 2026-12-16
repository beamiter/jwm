#include "face.h"
#include <math.h>

/* Logical pixels at the resident widget size. Input and drawing share the
 * same geometry, including when the standalone window is letterboxed. */
#define WIDTH 460.
#define HEIGHT 261.
#define CONTROL_Y 207.
#define CONTROL_W 112.
#define CONTROL_H 42.
static const double centers[]={0,104,230,356};
static const GdkRGBA white={1,1,1,1};
static const GdkRGBA shadow={.02,.07,.15,1};

ClockControl face_hit(int width,int height,double x,double y) {
    double scale=MIN(width/WIDTH,height/HEIGHT);
    if(scale<=0) return CONTROL_NONE;
    x=(x-width/2.)/scale+WIDTH/2.;
    y=(y-height/2.)/scale+HEIGHT/2.;
    for(int i=CONTROL_LOCATION;i<=CONTROL_ALARM;i++) {
        double dx=MAX(0.,fabs(x-centers[i])-CONTROL_W/2+16);
        double dy=MAX(0.,fabs(y-CONTROL_Y)-CONTROL_H/2+16);
        if(dx*dx+dy*dy<=16*16)
            return i==CONTROL_TIMER && x<centers[i]-13?CONTROL_QUICK:i;
    }
    return CONTROL_NONE;
}
static void ink(cairo_t *cr,GdkRGBA c,double alpha) {
    cairo_set_source_rgba(cr,c.red,c.green,c.blue,alpha);
}
static void stop(cairo_pattern_t *p,double at,GdkRGBA c,double alpha) {
    cairo_pattern_add_color_stop_rgba(p,at,c.red,c.green,c.blue,alpha);
}
static void circle(cairo_t *cr,double x,double y,double r) {
    cairo_new_sub_path(cr);
    cairo_arc(cr,x,y,r,0,2*G_PI);
}
/* Ease each corner into a flat edge like Shell Hub's continuous corners. */
static void sheet(cairo_t *cr,double x,double y,double w,double h,double r) {
    /* Match the Hub shader's exponent 4.2 on the outer pane. */
    double b=r*(h>CONTROL_H+6?.08:.23),right=x+w,bottom=y+h;
    cairo_new_sub_path(cr);
    cairo_move_to(cr,x+r,y);
    cairo_line_to(cr,right-r,y);
    cairo_curve_to(cr,right-b,y,right,y+b,right,y+r);
    cairo_line_to(cr,right,bottom-r);
    cairo_curve_to(cr,right,bottom-b,right-b,bottom,right-r,bottom);
    cairo_line_to(cr,x+r,bottom);
    cairo_curve_to(cr,x+b,bottom,x,bottom-b,x,bottom-r);
    cairo_line_to(cr,x,y+r);
    cairo_curve_to(cr,x,y+b,x+b,y,x+r,y);
    cairo_close_path(cr);
}

static void glass_panel(cairo_t *cr,const ClockTheme *theme) {
    double r=CLAMP(theme->radius,18,36);
    double opacity=CLAMP(theme->surface.alpha,.60,.80);
    gboolean dark=theme->text.green>.5;
    cairo_save(cr);
    sheet(cr,1,1,WIDTH-2,HEIGHT-2,r);
    cairo_clip(cr);
    cairo_pattern_t *body=cairo_pattern_create_linear(0,0,60,HEIGHT);
    stop(body,0,theme->surface,opacity+.09);
    stop(body,.62,theme->surface,opacity-.04);
    stop(body,1,theme->surface,opacity+.02);
    cairo_set_source(cr,body); cairo_paint(cr); cairo_pattern_destroy(body);

    /* A broad reflection falls off well before the time. The narrow bevel
     * shades the inside edge without darkening the transparent corners. */
    cairo_pattern_t *light=cairo_pattern_create_radial(110,-90,0,110,-90,315);
    stop(light,0,white,dark?.15:.52);
    stop(light,.9,white,0);
    cairo_set_source(cr,light); cairo_paint(cr); cairo_pattern_destroy(light);
    for(int i=1;i<=7;i++) {
        sheet(cr,1,1,WIDTH-2,HEIGHT-2,r);
        cairo_set_line_width(cr,2*i);
        ink(cr,shadow,.022/i+.004); cairo_stroke(cr);
    }
    cairo_restore(cr);
    cairo_pattern_t *rim=cairo_pattern_create_linear(55,0,WIDTH-55,HEIGHT);
    stop(rim,0,white,.96); stop(rim,.25,white,.44);
    stop(rim,.52,white,.18); stop(rim,.83,white,.42); stop(rim,1,white,.91);
    sheet(cr,1,1,WIDTH-2,HEIGHT-2,r);
    cairo_set_line_width(cr,1.6); cairo_set_source(cr,rim); cairo_stroke(cr);
    cairo_pattern_destroy(rim);
}

static PangoLayout *layout(cairo_t *cr,const char *spec,const char *text,double size,int weight) {
    PangoLayout *p=pango_cairo_create_layout(cr);
    PangoFontDescription *f=pango_font_description_from_string(spec);
    pango_font_description_set_absolute_size(f,size*PANGO_SCALE);
    pango_font_description_set_weight(f,weight);
    pango_layout_set_font_description(p,f);
    pango_font_description_free(f);
    pango_layout_set_text(p,text,-1);
    PangoAttrList *attrs=pango_attr_list_new();
    pango_attr_list_insert(attrs,pango_attr_font_features_new("tnum=1"));
    pango_layout_set_attributes(p,attrs);
    pango_attr_list_unref(attrs);
    return p;
}
static void text_shadow(cairo_t *cr,double radius) {
    cairo_path_t *path=cairo_copy_path(cr);
    cairo_save(cr);
    cairo_new_path(cr);
    cairo_translate(cr,0,radius*.24);
    cairo_append_path(cr,path);
    for(int i=8;i>=1;i--) {
        ink(cr,shadow,.115-.012*i);
        cairo_set_line_width(cr,i*radius*.32);
        cairo_stroke_preserve(cr);
    }
    ink(cr,shadow,.2); cairo_fill(cr);
    cairo_restore(cr);
    cairo_append_path(cr,path);
    cairo_path_destroy(path);
}
static void label(cairo_t *cr,const ClockTheme *theme,const char *text,double x,double y,
                  double size,double max,GdkRGBA color,gboolean shade) {
    g_autoptr(PangoLayout) p=layout(cr,theme->font,text,size,PANGO_WEIGHT_SEMIBOLD);
    PangoRectangle b;
    pango_layout_get_pixel_extents(p,&b,NULL);
    double scale=b.width>max?max/b.width:1.;
    cairo_save(cr); cairo_translate(cr,x,y); cairo_scale(cr,scale,scale);
    cairo_move_to(cr,-b.width/2.-b.x,-b.height/2.-b.y);
    if(shade) {
        pango_cairo_layout_path(cr,p);
        text_shadow(cr,2.4);
        ink(cr,color,1); cairo_fill(cr);
    } else {
        ink(cr,color,1); pango_cairo_show_layout(cr,p);
    }
    cairo_restore(cr);
}
static void digits(cairo_t *cr,const ClockFace *face) {
    /* Keep the colon and both pairs stationary across minute boundaries. */
    const char *spec="Lato, Sans";
    char hh[3]={face->time[0],face->time[1],0};
    const char *pairs[]={hh,face->time+3};
    g_autoptr(PangoLayout) p=layout(cr,spec,"00",128,PANGO_WEIGHT_SEMIBOLD);
    PangoRectangle bounds;
    pango_layout_get_pixel_extents(p,&bounds,NULL);
    double scale=MIN(144./MAX(1,bounds.width),92./MAX(1,bounds.height));
    for(int i=0;i<2;i++) {
        pango_layout_set_text(p,pairs[i],-1);
        cairo_save(cr);
        cairo_translate(cr,230+(i?1:-1)*92,117);
        cairo_scale(cr,scale,scale);
        cairo_move_to(cr,-bounds.width/2.-bounds.x,-bounds.height/2.-bounds.y);
        pango_cairo_layout_path(cr,p);
        cairo_restore(cr);
    }
    if(!face->glass) text_shadow(cr,6);
    GdkRGBA color=face->glass?face->theme->text:white;
    ink(cr,color,1); cairo_fill(cr);
    circle(cr,230,98,6.5); circle(cr,230,136,6.5);
    if(!face->glass) text_shadow(cr,3);
    ink(cr,face->glass?face->theme->accent:white,1);
    cairo_fill(cr);
}

static void symbol(cairo_t *cr,int index,double fraction) {
    cairo_set_line_width(cr,1.7);
    if(index==CONTROL_TIMER) {
        circle(cr,0,0,9);
        if(fraction>0) {
            ink(cr,white,.42); cairo_stroke(cr);
            cairo_arc(cr,0,0,9,-G_PI/2,2*G_PI*fraction-G_PI/2);
            ink(cr,white,1); cairo_stroke(cr);
            cairo_rectangle(cr,-3,-4,2,8); cairo_rectangle(cr,1,-4,2,8); cairo_fill(cr);
        } else {
            cairo_stroke(cr);
            cairo_move_to(cr,-2.2,-4.2); cairo_line_to(cr,4.6,0);
            cairo_line_to(cr,-2.2,4.2); cairo_close_path(cr); cairo_fill(cr);
        }
    } else if(index==CONTROL_ALARM) {
        circle(cr,0,1,7.3);
        cairo_move_to(cr,0,-3); cairo_line_to(cr,0,1); cairo_line_to(cr,3,2.5);
        for(int sign=-1;sign<=1;sign+=2) {
            cairo_move_to(cr,sign*5,-8.8); cairo_line_to(cr,sign*8.5,-6);
            cairo_move_to(cr,sign*4.5,7); cairo_line_to(cr,sign*6,9);
        }
        cairo_stroke(cr);
    } else {
        cairo_arc(cr,0,4,5.4,G_PI,2*G_PI);
        cairo_move_to(cr,-10,4); cairo_line_to(cr,10,4);
        cairo_move_to(cr,-6.5,8); cairo_line_to(cr,6.5,8);
        cairo_move_to(cr,0,-10); cairo_line_to(cr,0,-5);
        cairo_move_to(cr,-2.8,-7.5); cairo_line_to(cr,0,-4.8); cairo_line_to(cr,2.8,-7.5);
        for(int sign=-1;sign<=1;sign+=2) {
            cairo_move_to(cr,sign*6,-2); cairo_line_to(cr,sign*7.8,-3.8);
        }
        cairo_stroke(cr);
    }
}
static void control(cairo_t *cr,const ClockFace *face,int index,const char *text) {
    const ClockTheme *theme=face->theme;
    gboolean selected=index==CONTROL_TIMER||(index==CONTROL_ALARM&&face->armed);
    gboolean dark=theme->text.green>.5;
    GdkRGBA base=selected?theme->accent:theme->surface;
    double x=centers[index],y=CONTROL_Y;
    cairo_save(cr);
    cairo_translate(cr,x,y);
    for(int i=1;i<=3;i++) {
        sheet(cr,-CONTROL_W/2-i,-CONTROL_H/2+2-i,CONTROL_W+2*i,CONTROL_H+2*i,16+i);
        ink(cr,shadow,.036); cairo_fill(cr);
    }
    sheet(cr,-CONTROL_W/2,-CONTROL_H/2,CONTROL_W,CONTROL_H,16);
    cairo_pattern_t *g=cairo_pattern_create_linear(0,-21,0,21);
    stop(g,0,base,selected?.99:dark?.90:.86);
    stop(g,1,base,selected?.92:dark?.76:.66);
    cairo_set_source(cr,g); cairo_fill_preserve(cr); cairo_pattern_destroy(g);
    if(face->hover==(ClockControl)index || (face->hover==CONTROL_QUICK&&index==CONTROL_TIMER)) {
        ink(cr,selected?shadow:theme->accent,.16); cairo_fill_preserve(cr);
    }
    ink(cr,white,selected?.40:dark?.26:.65); cairo_set_line_width(cr,1);
    cairo_stroke(cr);

    cairo_save(cr); cairo_translate(cr,-31,0);
    ink(cr,selected?white:theme->text,1);
    symbol(cr,index,face->paused?0:face->remaining); cairo_restore(cr);
    label(cr,theme,text,13,0,index==CONTROL_TIMER?17:14,64,
          selected?white:theme->text,FALSE);
    cairo_restore(cr);
}
void draw_face(cairo_t *cr,int width,int height,const ClockFace *face) {
    cairo_save(cr);
    cairo_set_operator(cr,CAIRO_OPERATOR_CLEAR); cairo_paint(cr);
    cairo_set_operator(cr,CAIRO_OPERATOR_OVER);
    double scale=MIN(width/WIDTH,height/HEIGHT);
    cairo_translate(cr,(width-WIDTH*scale)/2,(height-HEIGHT*scale)/2);
    cairo_scale(cr,scale,scale);
    cairo_set_line_join(cr,CAIRO_LINE_JOIN_ROUND);
    cairo_set_line_cap(cr,CAIRO_LINE_CAP_ROUND);
    if(face->glass) glass_panel(cr,face->theme);
    GdkRGBA muted=face->glass?face->theme->muted:white;
    gboolean lunar=strstr(face->date,"·")!=NULL;
    if(!lunar) {
        ink(cr,muted,.46); cairo_set_line_width(cr,1);
        cairo_move_to(cr,103,39); cairo_line_to(cr,142,39);
        cairo_move_to(cr,318,39); cairo_line_to(cr,357,39); cairo_stroke(cr);
    }
    label(cr,face->theme,face->date,230,39,17,lunar?385:162,muted,!face->glass);
    digits(cr,face);
    control(cr,face,CONTROL_LOCATION,face->sunset);
    control(cr,face,CONTROL_TIMER,face->timer);
    control(cr,face,CONTROL_ALARM,face->alarm);
    if(*face->notice) label(cr,face->theme,face->notice,230,244,12,394,muted,!face->glass);
    cairo_restore(cr);
}
