/* Minimal test-only wlr virtual pointer client. IPC cursor warps alone do not
 * exercise Sway's interactive resize grab on a headless seat. No input reaches
 * the user's compositor: WAYLAND_DISPLAY belongs to real_terminal.py's Sway.
 *
 * Only the stable v1 request prefix we send is described here. The pointer and
 * its manager have no events; disconnecting destroys both server resources.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <wayland-client.h>

static const struct wl_message pointer_requests[] = {
    {"motion", "uff", NULL},
    {"motion_absolute", "uuuuu", NULL},
    {"button", "uuu", NULL},
    {"axis", "uuf", NULL},
    {"frame", "", NULL},
};
static const struct wl_interface pointer_interface = {
    "zwlr_virtual_pointer_v1", 1, 5, pointer_requests, 0, NULL,
};
static const struct wl_interface *create_types[] = {
    &wl_seat_interface, &pointer_interface,
};
static const struct wl_message manager_requests[] = {
    {"create_virtual_pointer", "?on", create_types},
};
static const struct wl_interface manager_interface = {
    "zwlr_virtual_pointer_manager_v1", 1, 1, manager_requests, 0, NULL,
};
static struct wl_proxy *pointer;

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
    (void)data;
    (void)version;
    if (strcmp(interface, manager_interface.name) == 0) {
        struct wl_proxy *manager = wl_registry_bind(registry, name, &manager_interface, 1);
        pointer = wl_proxy_marshal_flags(manager, 0, &pointer_interface, 1, 0, NULL, NULL);
    }
}

static void removed(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

int main(void) {
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    const struct wl_registry_listener listener = {global, removed};
    wl_registry_add_listener(registry, &listener, NULL);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 || !pointer)
        return 2;
    puts("ready");
    fflush(stdout);

    char op;
    int x, y;
    while (scanf(" %c %d %d", &op, &x, &y) == 3) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        uint32_t ms = (uint32_t)(now.tv_sec * 1000 + now.tv_nsec / 1000000);
        switch (op) {
        case 'a': /* Absolute point in the test's fixed 1200x800 output. */
            wl_proxy_marshal_flags(pointer, 1, NULL, 1, 0, ms, x, y, 1200, 800);
            break;
        case 'm':
            wl_proxy_marshal_flags(pointer, 0, NULL, 1, 0, ms,
                                   wl_fixed_from_int(x), wl_fixed_from_int(y));
            break;
        case 'b': /* Linux button code, pressed/released. */
            wl_proxy_marshal_flags(pointer, 2, NULL, 1, 0, ms, x, y);
            break;
        default:
            return 3;
        }
        wl_proxy_marshal_flags(pointer, 4, NULL, 1, 0);
        if (wl_display_roundtrip(display) < 0) return 4;
        puts("ok");
        fflush(stdout);
    }
    wl_display_disconnect(display);
    return 0;
}
