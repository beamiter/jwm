/* Private Flatpak FileChooser fixture. Intentionally no host filesystem grant. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <gio/gio.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static const char save_payload[] = "JWM Flatpak selected destination payload\n";
static char *handle;
static GVariant *response;

static void
on_response(GDBusConnection *bus, const char *sender, const char *path,
            const char *interface, const char *signal, GVariant *value, void *data)
{
    (void)bus; (void)sender; (void)interface; (void)signal; (void)data;
    if (g_strcmp0(path, handle) == 0 && !response)
        response = g_variant_ref(value);
}

static gboolean
direct_denied(const char *path)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0)
        return errno == ENOENT || errno == EACCES || errno == EPERM;
    close(fd);
    return FALSE;
}

static void
fail(const char *reason)
{
    g_printerr("sandbox-failure: %s\n", reason);
    _exit(1);
}

int
main(int argc, char **argv)
{
    const char *desktop = "org.freedesktop.portal.Desktop";
    GError *error = NULL;
    if (argc != 6 || access("/.flatpak-info", R_OK) != 0 ||
        g_strcmp0(g_getenv("FLATPAK_ID"), "org.jwm.FilesProbe") != 0)
        fail("not the installed Flatpak fixture");
    const char *mode = argv[1], *directory = argv[2], *target = argv[3];
    const char *other = argv[4], *title = argv[5];
    gboolean save = g_str_equal(mode, "save"), cancel = g_str_equal(mode, "cancel");
    if (!save && !cancel && !g_str_equal(mode, "open"))
        fail("invalid mode");

    g_autofree char *source = g_build_filename(directory, target, NULL);
    g_autofree char *decoy = g_build_filename(directory, other, NULL);
    if (!direct_denied(source) || !direct_denied(decoy))
        fail("fixture or decoy already visible before consent");
    printf("sandbox-preflight: exact-and-decoy-denied mode=%s\n", mode);
    fflush(stdout);

    g_autoptr(GDBusConnection) bus = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &error);
    if (!bus)
        fail(error->message);
    guint subscription = g_dbus_connection_signal_subscribe(
        bus, desktop, "org.freedesktop.portal.Request", "Response", NULL, NULL,
        G_DBUS_SIGNAL_FLAGS_NONE, on_response, NULL, NULL);
    GVariantBuilder opts;
    g_variant_builder_init(&opts, G_VARIANT_TYPE_VARDICT);
    g_autofree char *token = g_strdup_printf("jwm_probe_%s", mode);
    g_variant_builder_add(&opts, "{sv}", "handle_token", g_variant_new_string(token));
    g_variant_builder_add(&opts, "{sv}", "current_folder", g_variant_new_bytestring(directory));
    if (save)
        g_variant_builder_add(&opts, "{sv}", "current_name", g_variant_new_string(target));
    else
        g_variant_builder_add(&opts, "{sv}", "directory", g_variant_new_boolean(TRUE));
    g_autoptr(GVariant) issued = g_dbus_connection_call_sync(
        bus, desktop, "/org/freedesktop/portal/desktop", "org.freedesktop.portal.FileChooser",
        save ? "SaveFile" : "OpenFile", g_variant_new("(ssa{sv})", "", title, &opts),
        G_VARIANT_TYPE("(o)"), G_DBUS_CALL_FLAGS_NONE, 8000, NULL, &error);
    if (!issued)
        fail(error->message);
    g_variant_get(issued, "(o)", &handle);

    gint64 deadline = g_get_monotonic_time() + 25 * G_TIME_SPAN_SECOND;
    while (!response && g_get_monotonic_time() < deadline) {
        while (g_main_context_iteration(NULL, FALSE))
            ;
        g_usleep(10000);
    }
    if (!response)
        fail("no public chooser response");
    g_dbus_connection_signal_unsubscribe(bus, subscription);
    guint code;
    g_autoptr(GVariant) options = NULL;
    g_variant_get(response, "(u@a{sv})", &code, &options);
    g_autoptr(GVariant) uris = g_variant_lookup_value(options, "uris", G_VARIANT_TYPE_STRING_ARRAY);
    if (cancel) {
        if ((code != 1 && code != 2) || (uris && g_variant_n_children(uris)) ||
            !direct_denied(source) || !direct_denied(decoy))
            fail("cancellation granted a file");
        printf("sandbox-cancel: status=%u uris=0\n", code);
        return 0;
    }
    if (code != 0 || !uris || g_variant_n_children(uris) != 1)
        fail("expected one accepted file URI");
    const char *uri;
    g_variant_get_child(uris, 0, "&s", &uri);
    g_autofree char *document = g_filename_from_uri(uri, NULL, &error);
    const char *runtime = g_getenv("XDG_RUNTIME_DIR");
    g_autofree char *mount = runtime ? g_build_filename(runtime, "doc", NULL) : NULL;
    g_autofree char *prefix = mount ? g_strconcat(mount, "/", NULL) : NULL;
    gboolean denied_source = direct_denied(source), denied_decoy = direct_denied(decoy);
    if (!document || !prefix || !g_str_has_prefix(document, prefix) || !denied_source || !denied_decoy) {
        g_printerr("grant-path diagnostic: uri=%s mount=%s direct-denied=%d decoy-denied=%d\n",
                   uri, mount ? mount : "(unset)", denied_source, denied_decoy);
        fail("not a grant through the app-scoped document mount");
    }
    const char *crossing = document + strlen(prefix);
    const char *sep = strchr(crossing, '/');
    if (!sep || sep == crossing || !g_str_equal(sep + 1, target))
        fail("document id or exact selected basename did not match");
    g_autofree char *id = g_strndup(crossing, (gsize)(sep - crossing));
    if (strspn(id, "0123456789abcdef") != strlen(id))
        fail("invalid document id");

    if (save) {
        int fd = open(document, O_WRONLY | O_CLOEXEC | O_NOFOLLOW);
        if (fd < 0 && errno == ENOENT)
            fd = open(document, O_WRONLY | O_CLOEXEC | O_NOFOLLOW | O_CREAT | O_EXCL, 0600);
        struct stat status;
        if (fd < 0 || fstat(fd, &status) != 0 || !S_ISREG(status.st_mode) || status.st_size != 0)
            fail("document was unavailable or already had payload before explicit save");
        if (write(fd, save_payload, sizeof save_payload - 1) != (ssize_t)(sizeof save_payload - 1) ||
            fsync(fd) != 0 || close(fd) != 0)
            fail("document grant could not persist save payload");
    }
    g_autofree char *payload = NULL;
    gsize size = 0;
    g_autofree char *content = save ? g_strdup(document) : g_build_filename(document, "identity.txt", NULL);
    if (!g_file_get_contents(content, &payload, &size, &error))
        fail(error->message);
    g_autofree char *sha = g_compute_checksum_for_data(G_CHECKSUM_SHA256, (guchar *)payload, size);
    printf("sandbox-document: mode=%s id=%s sha256=%s\n", mode, id, sha);
    return 0;
}
