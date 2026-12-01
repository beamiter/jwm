#include <gtk/gtk.h>
#include <GL/gl.h>
int main(void) {
  gtk_init();
  GtkWidget *window=gtk_window_new();
  gtk_widget_realize(window);
  GError *error=NULL;
  GdkGLContext *context=gdk_surface_create_gl_context(gtk_native_get_surface(GTK_NATIVE(window)),&error);
  if(!context || !gdk_gl_context_realize(context,&error)) {
    fprintf(stderr,"GL unavailable: %s\n",error ? error->message : "unknown"); return 1;
  }
  gdk_gl_context_make_current(context);
  printf("GL_VENDOR=%s\nGL_RENDERER=%s\nGL_VERSION=%s\n",glGetString(GL_VENDOR),glGetString(GL_RENDERER),glGetString(GL_VERSION));
  g_object_unref(context); gtk_window_destroy(GTK_WINDOW(window)); return 0;
}
