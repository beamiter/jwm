/* One scale-only transaction for the already authorized isolated virtual head. */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>
#include "output-client.h"

struct fixture {
    struct zwlr_output_manager_v1 *manager;
    struct zwlr_output_head_v1 *head;
    const char *expected;
    uint32_t serial;
    int count, result;
    bool matched, enabled, ready, invalid;
};

static int ignore_events(const void *unused, void *target, uint32_t opcode,
                         const struct wl_message *message, union wl_argument *args) {
    (void)unused; (void)target; (void)opcode; (void)message; (void)args;
    return 0;
}
static int head_events(const void *unused, void *target, uint32_t opcode,
                       const struct wl_message *message, union wl_argument *args) {
    (void)unused; (void)opcode;
    struct fixture *f = wl_proxy_get_user_data(target);
    if (!strcmp(message->name, "name"))
        f->matched = !strcmp(args[0].s, f->expected);
    else if (!strcmp(message->name, "enabled"))
        f->enabled = args[0].i != 0;
    else if (!strcmp(message->name, "mode"))
        wl_proxy_add_dispatcher((struct wl_proxy *)args[0].o, ignore_events, NULL, NULL);
    else if (!strcmp(message->name, "finished"))
        f->invalid = true;
    return 0;
}

static void head(void *ctx, struct zwlr_output_manager_v1 *mgr,
                 struct zwlr_output_head_v1 *h) {
    (void)mgr;
    struct fixture *f = ctx;
    f->count++;
    if (f->count == 1) {
        f->head = h;
        wl_proxy_add_dispatcher((struct wl_proxy *)h, head_events, NULL, f);
    } else {
        wl_proxy_add_dispatcher((struct wl_proxy *)h, ignore_events, NULL, NULL);
    }
}
static void done(void *ctx, struct zwlr_output_manager_v1 *mgr, uint32_t serial) {
    (void)mgr;
    struct fixture *f = ctx;
    f->ready = true;
    f->serial = serial;
}
static void finished(void *ctx, struct zwlr_output_manager_v1 *mgr) {
    (void)mgr;
    ((struct fixture *)ctx)->invalid = true;
}
static const struct zwlr_output_manager_v1_listener manager = {head, done, finished};

static void global(void *ctx, struct wl_registry *reg, uint32_t name,
                   const char *interface, uint32_t version) {
    struct fixture *f = ctx;
    if (version < 1 || strcmp(interface, zwlr_output_manager_v1_interface.name)) return;
    if (f->manager) { f->invalid = true; return; }
    f->manager = wl_registry_bind(reg, name, &zwlr_output_manager_v1_interface, 1);
    zwlr_output_manager_v1_add_listener(f->manager, &manager, f);
}
static void removed(void *ctx, struct wl_registry *reg, uint32_t name) {
    (void)ctx; (void)reg; (void)name;
}
static const struct wl_registry_listener registry = {global, removed};
static void succeeded(void *ctx, struct zwlr_output_configuration_v1 *c) {
    (void)c;
    ((struct fixture *)ctx)->result = 1;
}
static void failed(void *ctx, struct zwlr_output_configuration_v1 *c) {
    (void)c;
    ((struct fixture *)ctx)->result = -1;
}
static const struct zwlr_output_configuration_v1_listener cfg_listener = {succeeded, failed, failed};

int main(int argc, char **argv) {
    if (argc != 3 || strncmp(argv[1], "Virtual-", 8) ||
        !argv[1][8] || strspn(argv[1]+8, "0123456789") != strlen(argv[1]+8) ||
        (strcmp(argv[2], "1") && strcmp(argv[2], "1.25") && strcmp(argv[2], "1.5"))) return 2;
    struct fixture f = {.expected = argv[1]};
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &registry, &f);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 ||
        !f.ready || f.invalid || f.count != 1 || !f.matched || !f.enabled) return 1;
    struct zwlr_output_configuration_v1 *cfg =
        zwlr_output_manager_v1_create_configuration(f.manager, f.serial);
    zwlr_output_configuration_v1_add_listener(cfg, &cfg_listener, &f);
    struct zwlr_output_configuration_head_v1 *h = zwlr_output_configuration_v1_enable_head(cfg, f.head);
    zwlr_output_configuration_head_v1_set_scale(h, wl_fixed_from_double(strtod(argv[2], NULL)));
    zwlr_output_configuration_v1_apply(cfg);
    while (!f.result && !f.invalid) {
        if (wl_display_dispatch(display) < 0) return 1;
    }
    printf("Scale-only protocol result: head=%s scale=%s result=%d\n", argv[1], argv[2], f.result);
    wl_display_disconnect(display);
    return f.result == 1 && !f.invalid ? 0 : 1;
}
