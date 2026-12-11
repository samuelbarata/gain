#ifndef GAIN_COREAUDIO_BRIDGE_H
#define GAIN_COREAUDIO_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum GainMacEventKind {
    GAIN_MAC_EVENT_DEFAULT_DEVICE_CHANGED = 1,
    GAIN_MAC_EVENT_PROCESS_LIST_CHANGED = 2,
    GAIN_MAC_EVENT_MASTER_CHANGED = 3,
    GAIN_MAC_EVENT_PROCESS_RUNNING_CHANGED = 4,
    GAIN_MAC_EVENT_DEVICE_FORMAT_CHANGED = 5,
};

typedef void (*GainMacEventCallback)(void *user_data, uint32_t event_kind, uint32_t object_id);

typedef struct GainMacProcessInfo {
    uint32_t object_id;
    int32_t pid;
    int32_t owner_pid;
    uint32_t output_device_id;
    uint8_t is_running_output;
    uint8_t is_regular_app;
    uint8_t is_system_sounds;
    char bundle_id[256];
    char exe_path[1024];
    char app_name[256];
    char window_title[512];
} GainMacProcessInfo;

typedef struct GainMacWatcher GainMacWatcher;
typedef struct GainMacTap GainMacTap;

uint32_t gain_mac_get_default_output_device(void);
uint32_t gain_mac_get_default_system_output_device(void);
int32_t gain_mac_get_device_name(uint32_t device_id, char *buf, size_t buf_len);
int32_t gain_mac_get_device_uid(uint32_t device_id, char *buf, size_t buf_len);
int32_t gain_mac_get_device_volume(uint32_t device_id, float *out_volume, uint8_t *out_supported);
int32_t gain_mac_set_device_volume(uint32_t device_id, float volume);
int32_t gain_mac_get_device_mute(uint32_t device_id, uint8_t *out_muted, uint8_t *out_supported);
int32_t gain_mac_set_device_mute(uint32_t device_id, uint8_t muted);

size_t gain_mac_list_processes(GainMacProcessInfo **out_list);
void gain_mac_free_processes(GainMacProcessInfo *list);
int32_t gain_mac_get_window_title(int32_t pid, char *buf, size_t buf_len);

GainMacWatcher *gain_mac_watcher_create(GainMacEventCallback cb, void *user_data);
void gain_mac_watcher_set_device(GainMacWatcher *watcher, uint32_t device_id);
void gain_mac_watcher_set_processes(
    GainMacWatcher *watcher,
    const uint32_t *object_ids,
    size_t count
);
void gain_mac_watcher_destroy(GainMacWatcher *watcher);

GainMacTap *gain_mac_tap_create(
    uint64_t session_id,
    const uint32_t *process_object_ids,
    size_t process_count,
    uint32_t output_device_id,
    float initial_gain,
    uint8_t tap_auto_start,
    int32_t *out_status
);
int32_t gain_mac_tap_update_processes(
    GainMacTap *tap,
    const uint32_t *process_object_ids,
    size_t process_count
);
void gain_mac_tap_set_gain(GainMacTap *tap, float gain);
uint32_t gain_mac_tap_output_device(const GainMacTap *tap);
uint32_t gain_mac_tap_aggregate_device_id(const GainMacTap *tap);
void gain_mac_tap_destroy(GainMacTap *tap);

void gain_mac_activate_app(void);

#ifdef __cplusplus
}
#endif

#endif /* GAIN_COREAUDIO_BRIDGE_H */
