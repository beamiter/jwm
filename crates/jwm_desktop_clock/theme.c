/* Read the same semantic theme as jwm-shell, off GTK's main thread. */
#include "theme.h"
#include <gio/gunixsocketaddress.h>
#include <json-glib/json-glib.h>
#include <math.h>
#include <unistd.h>

static JsonObject *object_member(JsonObject *parent,const char *name) {
    JsonNode *node=json_object_get_member(parent,name);
    return node && JSON_NODE_HOLDS_OBJECT(node) ? json_node_get_object(node) : NULL;
}

static double number(JsonNode *node) {
    if(!node) return NAN;
    GType type=json_node_get_value_type(node);
    return type==G_TYPE_DOUBLE||type==G_TYPE_INT64 ? json_node_get_double(node) : NAN;
}

static gboolean color(JsonObject *tokens,const char *name,GdkRGBA *out) {
    JsonNode *node=json_object_get_member(tokens,name);
    if(!node||!JSON_NODE_HOLDS_ARRAY(node)) return FALSE;
    JsonArray *a=json_node_get_array(node);
    if(json_array_get_length(a)!=4) return FALSE;
    float rgba[4];
    for(int i=0;i<4;i++) {
        double value=number(json_array_get_element(a,i));
        if(!isfinite(value)||value<0||value>1) return FALSE;
        rgba[i]=value;
    }
    *out=(GdkRGBA){rgba[0],rgba[1],rgba[2],rgba[3]};
    return TRUE;
}

static ClockTheme *parse_theme(const char *line,gsize size) {
    g_autoptr(JsonParser) parser=json_parser_new();
    if(!json_parser_load_from_data(parser,line,size,NULL)) return NULL;
    JsonNode *root=json_parser_get_root(parser);
    if(!root||!JSON_NODE_HOLDS_OBJECT(root)) return NULL;
    JsonObject *response=json_node_get_object(root);
    JsonNode *ok=json_object_get_member(response,"success");
    if(!ok||json_node_get_value_type(ok)!=G_TYPE_BOOLEAN||!json_node_get_boolean(ok)) return NULL;
    JsonObject *data=object_member(response,"data");
    if(!data||number(json_object_get_member(data,"protocol_version"))!=1) return NULL;
    JsonObject *tokens=object_member(data,"tokens");
    g_autofree ClockTheme *theme=g_new0(ClockTheme,1);
    if(!tokens||!color(tokens,"surface",&theme->surface)||!color(tokens,"text",&theme->text)||
       !color(tokens,"muted",&theme->muted)||!color(tokens,"accent",&theme->accent)) return NULL;
    theme->radius=number(json_object_get_member(tokens,"radius"));
    if(!isfinite(theme->radius)||theme->radius<0||theme->radius>128) return NULL;
    JsonNode *font=json_object_get_member(data,"font");
    if(!font||json_node_get_value_type(font)!=G_TYPE_STRING) return NULL;
    const char *spec=json_node_get_string(font);
    if(!spec||!*spec||strlen(spec)>=sizeof theme->font||strpbrk(spec,"\n\r\t")) return NULL;
    g_strlcpy(theme->font,spec,sizeof theme->font);
    return g_steal_pointer(&theme);
}

static ClockTheme *read_theme(void) {
    const char *path=g_getenv("JWM_SOCKET");
    g_autofree char *fallback=NULL;
    if(!path) {
        const char *runtime=g_getenv("XDG_RUNTIME_DIR");
        if(!runtime||!g_path_is_absolute(runtime)) return NULL;
        path=fallback=g_build_filename(runtime,"jwm-ipc.sock",NULL);
    }
    if(!g_path_is_absolute(path)) return NULL;
    g_autoptr(GSocketAddress) addr=g_unix_socket_address_new(path);
    g_autoptr(GSocketClient) client=g_socket_client_new();
    g_socket_client_set_timeout(client,1);
    g_autoptr(GSocketConnection) conn=g_socket_client_connect(client,G_SOCKET_CONNECTABLE(addr),NULL,NULL);
    if(!conn) return NULL;
    GSocket *sock=g_socket_connection_get_socket(conn);
    g_autoptr(GCredentials) peer=g_socket_get_credentials(sock,NULL);
    if(!peer||g_credentials_get_unix_user(peer,NULL)!=geteuid()) return NULL;
    const char request[]="{\"query\":\"get_ui_theme\",\"args\":null}\n";
    if(!g_output_stream_write_all(g_io_stream_get_output_stream(G_IO_STREAM(conn)),
                                  request,sizeof request-1,NULL,NULL,NULL)) return NULL;
    char buf[32768];
    gint64 deadline=g_get_monotonic_time()+500*G_TIME_SPAN_MILLISECOND;
    for(gsize used=0;used<sizeof buf && g_get_monotonic_time()<deadline;) {
        gssize n=g_socket_receive(sock,buf+used,sizeof buf-used,NULL,NULL);
        if(n<=0) break;
        char *end=memchr(buf+used,'\n',n);
        if(end) return parse_theme(buf,end-buf);
        used+=n;
    }
    return NULL;
}
static void fetch(GTask *task,gpointer source,gpointer data,GCancellable *cancel) {
    (void)source; (void)data; (void)cancel;
    g_task_return_pointer(task,read_theme(),g_free);
}
void clock_theme_request(GAsyncReadyCallback callback,gpointer data) {
    g_autoptr(GTask) task=g_task_new(NULL,NULL,callback,data);
    g_task_run_in_thread(task,fetch);
}
