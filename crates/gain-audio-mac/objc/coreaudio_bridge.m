#import "coreaudio_bridge.h"

#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#import <libproc.h>
#import <math.h>
#import <stdatomic.h>
#import <stdlib.h>
#import <string.h>
#import <unistd.h>

static void copy_cstr(char *dst, size_t dst_len, const char *src) {
    if (dst == NULL || dst_len == 0) {
        return;
    }
    if (src == NULL) {
        dst[0] = '\0';
        return;
    }
    strlcpy(dst, src, dst_len);
}

static void copy_nsstring(char *dst, size_t dst_len, NSString *str) {
    if (str == nil) {
        copy_cstr(dst, dst_len, NULL);
        return;
    }
    copy_cstr(dst, dst_len, [str UTF8String]);
}

static NSString *get_cfstring_property(AudioObjectID obj, AudioObjectPropertySelector sel) {
    AudioObjectPropertyAddress addr = {
        .mSelector = sel,
        .mScope = kAudioObjectPropertyScopeGlobal,
        .mElement = kAudioObjectPropertyElementMain,
    };
    CFStringRef cf = NULL;
    UInt32 size = sizeof(CFStringRef);
    OSStatus st = AudioObjectGetPropertyData(obj, &addr, 0, NULL, &size, &cf);
    if (st != noErr || cf == NULL) {
        return nil;
    }
    return CFBridgingRelease(cf);
}

static uint32_t get_input_buffer_count(AudioDeviceID device_id) {
    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioDevicePropertyStreamConfiguration,
        .mScope = kAudioDevicePropertyScopeInput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    UInt32 size = 0;
    OSStatus st = AudioObjectGetPropertyDataSize(device_id, &addr, 0, NULL, &size);
    if (st != noErr || size == 0) {
        return 0;
    }
    AudioBufferList *abl = (AudioBufferList *)malloc(size);
    if (abl == NULL) {
        return 0;
    }
    uint32_t count = 0;
    if (AudioObjectGetPropertyData(device_id, &addr, 0, NULL, &size, abl) == noErr) {
        count = abl->mNumberBuffers;
    }
    free(abl);
    return count;
}

static uint32_t get_input_stream_count(AudioDeviceID device_id) {
    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioDevicePropertyStreams,
        .mScope = kAudioDevicePropertyScopeInput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device_id, &addr, 0, NULL, &size) != noErr) {
        return 0;
    }
    return size / (uint32_t)sizeof(AudioStreamID);
}

static AudioDeviceID resolve_physical_output_device(AudioDeviceID device_id) {
    if (device_id == kAudioObjectUnknown) {
        return kAudioObjectUnknown;
    }
    AudioObjectPropertyAddress class_addr = {
        .mSelector = kAudioObjectPropertyClass,
        .mScope = kAudioObjectPropertyScopeGlobal,
        .mElement = kAudioObjectPropertyElementMain,
    };
    AudioClassID cls = 0;
    UInt32 cls_size = sizeof(cls);
    if (AudioObjectGetPropertyData(device_id, &class_addr, 0, NULL, &cls_size, &cls) == noErr
        && cls == kAudioAggregateDeviceClassID) {
        // CoreAudio cannot nest an AggregateDevice inside another AggregateDevice;
        // unwrap to its main sub-device when present.
        NSString *main_uid = get_cfstring_property(device_id, kAudioAggregateDevicePropertyMainSubDevice);
        if (main_uid != nil && main_uid.length > 0) {
            AudioObjectPropertyAddress xlat = {
                .mSelector = kAudioHardwarePropertyTranslateUIDToDevice,
                .mScope = kAudioObjectPropertyScopeGlobal,
                .mElement = kAudioObjectPropertyElementMain,
            };
            CFStringRef uid_cf = (__bridge CFStringRef)main_uid;
            AudioDeviceID sub_id = kAudioObjectUnknown;
            UInt32 sub_size = sizeof(sub_id);
            if (AudioObjectGetPropertyData(
                    kAudioObjectSystemObject,
                    &xlat,
                    sizeof(uid_cf),
                    &uid_cf,
                    &sub_size,
                    &sub_id) == noErr
                && sub_id != kAudioObjectUnknown) {
                return sub_id;
            }
        }
    }
    return device_id;
}

// =============================================================================
// Device queries & master volume/mute
// =============================================================================

uint32_t gain_mac_get_default_output_device(void) {
    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioHardwarePropertyDefaultOutputDevice,
        .mScope = kAudioObjectPropertyScopeGlobal,
        .mElement = kAudioObjectPropertyElementMain,
    };
    AudioDeviceID dev_id = kAudioObjectUnknown;
    UInt32 size = sizeof(dev_id);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &size, &dev_id) != noErr) {
        return kAudioObjectUnknown;
    }
    return dev_id;
}

uint32_t gain_mac_get_default_system_output_device(void) {
    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioHardwarePropertyDefaultSystemOutputDevice,
        .mScope = kAudioObjectPropertyScopeGlobal,
        .mElement = kAudioObjectPropertyElementMain,
    };
    AudioDeviceID dev_id = kAudioObjectUnknown;
    UInt32 size = sizeof(dev_id);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &size, &dev_id) != noErr) {
        return gain_mac_get_default_output_device();
    }
    return dev_id;
}

int32_t gain_mac_get_device_name(uint32_t device_id, char *buf, size_t buf_len) {
    @autoreleasepool {
        NSString *name = get_cfstring_property(device_id, kAudioObjectPropertyName);
        if (name == nil) {
            copy_cstr(buf, buf_len, NULL);
            return -1;
        }
        copy_nsstring(buf, buf_len, name);
        return 0;
    }
}

int32_t gain_mac_get_device_uid(uint32_t device_id, char *buf, size_t buf_len) {
    @autoreleasepool {
        NSString *uid = get_cfstring_property(device_id, kAudioDevicePropertyDeviceUID);
        if (uid == nil) {
            copy_cstr(buf, buf_len, NULL);
            return -1;
        }
        copy_nsstring(buf, buf_len, uid);
        return 0;
    }
}

int32_t gain_mac_get_device_volume(uint32_t device_id, float *out_volume, uint8_t *out_supported) {
    if (out_volume) *out_volume = 1.0f;
    if (out_supported) *out_supported = 0;
    if (device_id == kAudioObjectUnknown) {
        return -1;
    }

    AudioObjectPropertyAddress virt_addr = {
        .mSelector = kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    if (AudioObjectHasProperty(device_id, &virt_addr)) {
        Float32 vol = 1.0f;
        UInt32 size = sizeof(vol);
        if (AudioObjectGetPropertyData(device_id, &virt_addr, 0, NULL, &size, &vol) == noErr) {
            if (out_volume) *out_volume = fminf(fmaxf(vol, 0.0f), 1.0f);
            if (out_supported) *out_supported = 1;
            return 0;
        }
    }

    AudioObjectPropertyAddress scalar_addr = {
        .mSelector = kAudioDevicePropertyVolumeScalar,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    if (AudioObjectHasProperty(device_id, &scalar_addr)) {
        Float32 vol = 1.0f;
        UInt32 size = sizeof(vol);
        if (AudioObjectGetPropertyData(device_id, &scalar_addr, 0, NULL, &size, &vol) == noErr) {
            if (out_volume) *out_volume = fminf(fmaxf(vol, 0.0f), 1.0f);
            if (out_supported) *out_supported = 1;
            return 0;
        }
    }

    Float32 sum = 0.0f;
    int ch_count = 0;
    for (UInt32 ch = 1; ch <= 2; ch++) {
        scalar_addr.mElement = ch;
        if (AudioObjectHasProperty(device_id, &scalar_addr)) {
            Float32 vol = 1.0f;
            UInt32 size = sizeof(vol);
            if (AudioObjectGetPropertyData(device_id, &scalar_addr, 0, NULL, &size, &vol) == noErr) {
                sum += vol;
                ch_count++;
            }
        }
    }
    if (ch_count > 0) {
        if (out_volume) *out_volume = fminf(fmaxf(sum / (Float32)ch_count, 0.0f), 1.0f);
        if (out_supported) *out_supported = 1;
        return 0;
    }

    return 0;
}

int32_t gain_mac_set_device_volume(uint32_t device_id, float volume) {
    if (device_id == kAudioObjectUnknown) {
        return -1;
    }
    Float32 clamped = fminf(fmaxf(volume, 0.0f), 1.0f);

    AudioObjectPropertyAddress virt_addr = {
        .mSelector = kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    Boolean settable = false;
    if (AudioObjectHasProperty(device_id, &virt_addr)
        && AudioObjectIsPropertySettable(device_id, &virt_addr, &settable) == noErr
        && settable) {
        return AudioObjectSetPropertyData(device_id, &virt_addr, 0, NULL, sizeof(clamped), &clamped);
    }

    AudioObjectPropertyAddress scalar_addr = {
        .mSelector = kAudioDevicePropertyVolumeScalar,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    if (AudioObjectHasProperty(device_id, &scalar_addr)
        && AudioObjectIsPropertySettable(device_id, &scalar_addr, &settable) == noErr
        && settable) {
        return AudioObjectSetPropertyData(device_id, &scalar_addr, 0, NULL, sizeof(clamped), &clamped);
    }

    int set_any = 0;
    for (UInt32 ch = 1; ch <= 2; ch++) {
        scalar_addr.mElement = ch;
        if (AudioObjectHasProperty(device_id, &scalar_addr)
            && AudioObjectIsPropertySettable(device_id, &scalar_addr, &settable) == noErr
            && settable) {
            if (AudioObjectSetPropertyData(device_id, &scalar_addr, 0, NULL, sizeof(clamped), &clamped) == noErr) {
                set_any = 1;
            }
        }
    }
    return set_any ? 0 : -1;
}

int32_t gain_mac_get_device_mute(uint32_t device_id, uint8_t *out_muted, uint8_t *out_supported) {
    if (out_muted) *out_muted = 0;
    if (out_supported) *out_supported = 0;
    if (device_id == kAudioObjectUnknown) {
        return -1;
    }

    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioDevicePropertyMute,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    for (UInt32 elem = 0; elem <= 1; elem++) {
        addr.mElement = elem;
        if (AudioObjectHasProperty(device_id, &addr)) {
            UInt32 muted = 0;
            UInt32 size = sizeof(muted);
            if (AudioObjectGetPropertyData(device_id, &addr, 0, NULL, &size, &muted) == noErr) {
                if (out_muted) *out_muted = muted != 0 ? 1 : 0;
                if (out_supported) *out_supported = 1;
                return 0;
            }
        }
    }
    return 0;
}

int32_t gain_mac_set_device_mute(uint32_t device_id, uint8_t muted) {
    if (device_id == kAudioObjectUnknown) {
        return -1;
    }
    UInt32 val = muted ? 1 : 0;
    AudioObjectPropertyAddress addr = {
        .mSelector = kAudioDevicePropertyMute,
        .mScope = kAudioDevicePropertyScopeOutput,
        .mElement = kAudioObjectPropertyElementMain,
    };
    Boolean settable = false;
    if (AudioObjectHasProperty(device_id, &addr)
        && AudioObjectIsPropertySettable(device_id, &addr, &settable) == noErr
        && settable) {
        return AudioObjectSetPropertyData(device_id, &addr, 0, NULL, sizeof(val), &val);
    }

    int set_any = 0;
    for (UInt32 ch = 1; ch <= 2; ch++) {
        addr.mElement = ch;
        if (AudioObjectHasProperty(device_id, &addr)
            && AudioObjectIsPropertySettable(device_id, &addr, &settable) == noErr
            && settable) {
            if (AudioObjectSetPropertyData(device_id, &addr, 0, NULL, sizeof(val), &val) == noErr) {
                set_any = 1;
            }
        }
    }
    return set_any ? 0 : -1;
}

// =============================================================================
// Process enumeration & metadata
// =============================================================================

static pid_t get_parent_pid(pid_t pid) {
    struct proc_bsdinfo bsd;
    memset(&bsd, 0, sizeof(bsd));
    int ret = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, sizeof(bsd));
    if (ret <= 0) {
        return 0;
    }
    return (pid_t)bsd.pbi_ppid;
}

static NSString *get_pid_exe_path(pid_t pid) {
    char path_buf[PROC_PIDPATHINFO_MAXSIZE];
    int len = proc_pidpath(pid, path_buf, sizeof(path_buf));
    if (len <= 0) {
        return nil;
    }
    return [NSString stringWithUTF8String:path_buf];
}

// Resolves a helper process (e.g. Chrome/Discord/Electron AudioService) to its owning
// top-level GUI `.app` when the helper binary lives inside the parent app bundle or
// shares its bundle ID prefix. Standalone CLI tools spawned inside Terminal stay separate.
static void resolve_owner_app(
    pid_t pid,
    NSString *proc_bundle_id,
    NSString *proc_exe_path,
    pid_t *out_owner_pid,
    NSRunningApplication * __autoreleasing *out_app
) {
    *out_owner_pid = pid;
    *out_app = nil;

    NSRunningApplication *direct = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    if (direct != nil && direct.activationPolicy == NSApplicationActivationPolicyRegular) {
        *out_owner_pid = pid;
        *out_app = direct;
        return;
    }

    pid_t cur = pid;
    for (int depth = 0; depth < 8; depth++) {
        pid_t ppid = get_parent_pid(cur);
        if (ppid <= 1 || ppid == cur) {
            break;
        }
        cur = ppid;

        NSRunningApplication *ancestor = [NSRunningApplication runningApplicationWithProcessIdentifier:cur];
        if (ancestor == nil || ancestor.activationPolicy != NSApplicationActivationPolicyRegular) {
            continue;
        }

        BOOL belongs = NO;
        NSString *bundle_path = ancestor.bundleURL.path;
        if (bundle_path != nil && bundle_path.length > 0 && proc_exe_path != nil) {
            NSString *prefix = [bundle_path hasSuffix:@"/"]
                ? bundle_path
                : [bundle_path stringByAppendingString:@"/"];
            if ([proc_exe_path hasPrefix:prefix]) {
                belongs = YES;
            }
        }
        if (!belongs && ancestor.bundleIdentifier != nil && proc_bundle_id != nil) {
            NSString *bprefix = [ancestor.bundleIdentifier stringByAppendingString:@"."];
            if ([proc_bundle_id isEqualToString:ancestor.bundleIdentifier]
                || [proc_bundle_id hasPrefix:bprefix]) {
                belongs = YES;
            }
        }

        if (belongs) {
            *out_owner_pid = cur;
            *out_app = ancestor;
            return;
        }
    }

    if (direct != nil) {
        *out_app = direct;
    }
}

static NSDictionary<NSNumber *, NSString *> *build_window_title_map(void) {
    NSMutableDictionary<NSNumber *, NSString *> *titles = [NSMutableDictionary dictionary];
    CFArrayRef window_list = CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID
    );
    if (window_list == NULL) {
        return titles;
    }
    NSArray *windows = CFBridgingRelease(window_list);
    for (NSDictionary *info in windows) {
        NSNumber *layer = info[(__bridge NSString *)kCGWindowLayer];
        if (layer != nil && layer.integerValue != 0) {
            continue;
        }
        NSNumber *owner_pid = info[(__bridge NSString *)kCGWindowOwnerPID];
        NSString *name = info[(__bridge NSString *)kCGWindowName];
        if (owner_pid == nil || name == nil) {
            continue;
        }
        NSString *trimmed = [name stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        if (trimmed.length == 0) {
            continue;
        }
        if (titles[owner_pid] == nil) {
            titles[owner_pid] = trimmed;
        }
    }
    return titles;
}

int32_t gain_mac_get_window_title(int32_t pid, char *buf, size_t buf_len) {
    @autoreleasepool {
        NSDictionary<NSNumber *, NSString *> *map = build_window_title_map();
        NSString *title = map[@(pid)];
        if (title == nil) {
            copy_cstr(buf, buf_len, NULL);
            return -1;
        }
        copy_nsstring(buf, buf_len, title);
        return 0;
    }
}

size_t gain_mac_list_processes(GainMacProcessInfo **out_list) {
    if (out_list == NULL) {
        return 0;
    }
    *out_list = NULL;

    @autoreleasepool {
        AudioObjectPropertyAddress list_addr = {
            .mSelector = kAudioHardwarePropertyProcessObjectList,
            .mScope = kAudioObjectPropertyScopeGlobal,
            .mElement = kAudioObjectPropertyElementMain,
        };
        UInt32 data_size = 0;
        if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &list_addr, 0, NULL, &data_size) != noErr
            || data_size == 0) {
            return 0;
        }

        size_t count = data_size / sizeof(AudioObjectID);
        AudioObjectID *obj_ids = (AudioObjectID *)calloc(count, sizeof(AudioObjectID));
        if (obj_ids == NULL) {
            return 0;
        }
        if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &list_addr, 0, NULL, &data_size, obj_ids) != noErr) {
            free(obj_ids);
            return 0;
        }
        count = data_size / sizeof(AudioObjectID);

        GainMacProcessInfo *infos = (GainMacProcessInfo *)calloc(count, sizeof(GainMacProcessInfo));
        if (infos == NULL) {
            free(obj_ids);
            return 0;
        }

        NSDictionary<NSNumber *, NSString *> *window_titles = build_window_title_map();
        pid_t self_pid = getpid();
        size_t out_count = 0;

        for (size_t i = 0; i < count; i++) {
            AudioObjectID obj_id = obj_ids[i];

            pid_t pid = 0;
            UInt32 pid_size = sizeof(pid);
            AudioObjectPropertyAddress pid_addr = {
                .mSelector = kAudioProcessPropertyPID,
                .mScope = kAudioObjectPropertyScopeGlobal,
                .mElement = kAudioObjectPropertyElementMain,
            };
            if (AudioObjectGetPropertyData(obj_id, &pid_addr, 0, NULL, &pid_size, &pid) != noErr || pid <= 0) {
                continue;
            }
            if (pid == self_pid) {
                continue;
            }

            NSString *bundle_id = get_cfstring_property(obj_id, kAudioProcessPropertyBundleID);
            NSString *proc_exe = get_pid_exe_path(pid);

            if ([bundle_id isEqualToString:@"com.apple.audio.Core-Audio-Driver-Service.helper"]
                || [bundle_id isEqualToString:@"com.apple.audiomxd"]
                || [proc_exe.lastPathComponent isEqualToString:@"coreaudiod"]) {
                continue;
            }

            UInt32 running_out = 0;
            UInt32 ro_size = sizeof(running_out);
            AudioObjectPropertyAddress ro_addr = {
                .mSelector = kAudioProcessPropertyIsRunningOutput,
                .mScope = kAudioObjectPropertyScopeGlobal,
                .mElement = kAudioObjectPropertyElementMain,
            };
            AudioObjectGetPropertyData(obj_id, &ro_addr, 0, NULL, &ro_size, &running_out);

            AudioDeviceID proc_out_dev = kAudioObjectUnknown;
            AudioObjectPropertyAddress dev_addr = {
                .mSelector = kAudioProcessPropertyDevices,
                .mScope = kAudioDevicePropertyScopeOutput,
                .mElement = kAudioObjectPropertyElementMain,
            };
            UInt32 dev_size = 0;
            if (AudioObjectGetPropertyDataSize(obj_id, &dev_addr, 0, NULL, &dev_size) == noErr
                && dev_size >= sizeof(AudioDeviceID)) {
                size_t dev_count = dev_size / sizeof(AudioDeviceID);
                AudioDeviceID *devs = (AudioDeviceID *)calloc(dev_count, sizeof(AudioDeviceID));
                if (devs != NULL) {
                    if (AudioObjectGetPropertyData(obj_id, &dev_addr, 0, NULL, &dev_size, devs) == noErr
                        && dev_size >= sizeof(AudioDeviceID)) {
                        proc_out_dev = devs[0];
                    }
                    free(devs);
                }
            }

            pid_t owner_pid = pid;
            NSRunningApplication *owner_app = nil;
            resolve_owner_app(pid, bundle_id, proc_exe, &owner_pid, &owner_app);

            BOOL is_regular = (owner_app != nil
                && owner_app.activationPolicy == NSApplicationActivationPolicyRegular);

            NSString *exe_path = (owner_pid != pid) ? get_pid_exe_path(owner_pid) : proc_exe;
            if (exe_path == nil) {
                exe_path = owner_app.executableURL.path ?: proc_exe;
            }
            NSString *effective_bundle = (owner_pid != pid && owner_app.bundleIdentifier != nil)
                ? owner_app.bundleIdentifier
                : (bundle_id ?: owner_app.bundleIdentifier);

            BOOL is_sys_sounds = ([effective_bundle isEqualToString:@"systemsoundserverd"]
                || [exe_path.lastPathComponent isEqualToString:@"systemsoundserverd"]);

            NSString *app_name = nil;
            if (is_sys_sounds) {
                app_name = @"System Sounds";
            } else if (owner_app.localizedName != nil && owner_app.localizedName.length > 0) {
                app_name = owner_app.localizedName;
            } else if ([effective_bundle isEqualToString:@"com.apple.WebKit.GPU"]) {
                app_name = @"Safari / WebKit Audio";
            } else if (exe_path != nil && exe_path.length > 0) {
                app_name = exe_path.lastPathComponent;
            } else if (effective_bundle != nil && effective_bundle.length > 0) {
                app_name = effective_bundle;
            } else {
                app_name = [NSString stringWithFormat:@"pid-%d", pid];
            }

            NSString *win_title = window_titles[@(owner_pid)];

            GainMacProcessInfo *slot = &infos[out_count++];
            slot->object_id = obj_id;
            slot->pid = pid;
            slot->owner_pid = owner_pid;
            slot->output_device_id = proc_out_dev;
            slot->is_running_output = running_out != 0 ? 1 : 0;
            slot->is_regular_app = is_regular ? 1 : 0;
            slot->is_system_sounds = is_sys_sounds ? 1 : 0;
            copy_nsstring(slot->bundle_id, sizeof(slot->bundle_id), effective_bundle);
            copy_nsstring(slot->exe_path, sizeof(slot->exe_path), exe_path);
            copy_nsstring(slot->app_name, sizeof(slot->app_name), app_name);
            copy_nsstring(slot->window_title, sizeof(slot->window_title), win_title);
        }

        free(obj_ids);
        *out_list = infos;
        return out_count;
    }
}

void gain_mac_free_processes(GainMacProcessInfo *list) {
    free(list);
}

// =============================================================================
// CoreAudio Property Listener Watcher (ARC-managed ObjC object)
// =============================================================================

@interface GainMacWatcherObj : NSObject {
@public
    dispatch_queue_t queue;
    GainMacEventCallback callback;
    void *user_data;
    _Atomic int active;

    AudioObjectPropertyListenerBlock default_dev_block;
    AudioObjectPropertyListenerBlock sys_dev_block;
    AudioObjectPropertyListenerBlock proc_list_block;

    AudioDeviceID watched_device;
    AudioObjectPropertyListenerBlock dev_vol_block;
    AudioObjectPropertyListenerBlock dev_scalar_block;
    AudioObjectPropertyListenerBlock dev_mute_block;
    AudioObjectPropertyListenerBlock dev_sr_block;
    AudioObjectPropertyListenerBlock dev_cfg_block;

    AudioObjectID *watched_procs;
    size_t watched_proc_count;
    AudioObjectPropertyListenerBlock proc_running_block;
}
@end

@implementation GainMacWatcherObj
- (void)dealloc {
    free(watched_procs);
    watched_procs = NULL;
}
@end

static void detach_device_listeners(GainMacWatcherObj *w) {
    if (w->watched_device == kAudioObjectUnknown) {
        return;
    }
    AudioDeviceID dev = w->watched_device;
    w->watched_device = kAudioObjectUnknown;

    AudioObjectPropertyAddress virt_addr = {
        kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress scalar_addr = {
        kAudioDevicePropertyVolumeScalar,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress mute_addr = {
        kAudioDevicePropertyMute,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress sr_addr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress cfg_addr = {
        kAudioDevicePropertyStreamConfiguration,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };

    if (w->dev_vol_block) {
        AudioObjectRemovePropertyListenerBlock(dev, &virt_addr, w->queue, w->dev_vol_block);
    }
    if (w->dev_scalar_block) {
        AudioObjectRemovePropertyListenerBlock(dev, &scalar_addr, w->queue, w->dev_scalar_block);
    }
    if (w->dev_mute_block) {
        AudioObjectRemovePropertyListenerBlock(dev, &mute_addr, w->queue, w->dev_mute_block);
    }
    if (w->dev_sr_block) {
        AudioObjectRemovePropertyListenerBlock(dev, &sr_addr, w->queue, w->dev_sr_block);
    }
    if (w->dev_cfg_block) {
        AudioObjectRemovePropertyListenerBlock(dev, &cfg_addr, w->queue, w->dev_cfg_block);
    }
}

static void detach_process_listeners(GainMacWatcherObj *w) {
    if (w->watched_procs == NULL || w->watched_proc_count == 0) {
        return;
    }
    AudioObjectPropertyAddress run_addr = {
        kAudioProcessPropertyIsRunningOutput,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress dev_addr = {
        kAudioProcessPropertyDevices,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    for (size_t i = 0; i < w->watched_proc_count; i++) {
        AudioObjectRemovePropertyListenerBlock(w->watched_procs[i], &run_addr, w->queue, w->proc_running_block);
        AudioObjectRemovePropertyListenerBlock(w->watched_procs[i], &dev_addr, w->queue, w->proc_running_block);
    }
    free(w->watched_procs);
    w->watched_procs = NULL;
    w->watched_proc_count = 0;
}

GainMacWatcher *gain_mac_watcher_create(GainMacEventCallback cb, void *user_data) {
    @autoreleasepool {
        GainMacWatcherObj *w = [[GainMacWatcherObj alloc] init];
        w->queue = dispatch_queue_create("com.gainmixer.coreaudio.events", DISPATCH_QUEUE_SERIAL);
        w->callback = cb;
        w->user_data = user_data;
        atomic_init(&w->active, 1);
        w->watched_device = kAudioObjectUnknown;

        __unsafe_unretained GainMacWatcherObj *unretained = w;

        w->default_dev_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_DEFAULT_DEVICE_CHANGED, 0);
            }
        };
        w->sys_dev_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_DEFAULT_DEVICE_CHANGED, 0);
            }
        };
        w->proc_list_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_PROCESS_LIST_CHANGED, 0);
            }
        };
        w->dev_vol_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_MASTER_CHANGED, 0);
            }
        };
        w->dev_scalar_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_MASTER_CHANGED, 0);
            }
        };
        w->dev_mute_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_MASTER_CHANGED, 0);
            }
        };
        w->dev_sr_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_DEVICE_FORMAT_CHANGED, 0);
            }
        };
        w->dev_cfg_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_DEVICE_FORMAT_CHANGED, 0);
            }
        };
        w->proc_running_block = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            if (atomic_load_explicit(&unretained->active, memory_order_acquire)) {
                unretained->callback(unretained->user_data, GAIN_MAC_EVENT_PROCESS_RUNNING_CHANGED, 0);
            }
        };

        AudioObjectPropertyAddress def_addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectPropertyAddress sys_addr = {
            kAudioHardwarePropertyDefaultSystemOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectPropertyAddress proc_addr = {
            kAudioHardwarePropertyProcessObjectList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };

        AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &def_addr, w->queue, w->default_dev_block);
        AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &sys_addr, w->queue, w->sys_dev_block);
        AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &proc_addr, w->queue, w->proc_list_block);

        return (GainMacWatcher *)CFBridgingRetain(w);
    }
}

void gain_mac_watcher_set_device(GainMacWatcher *watcher, uint32_t device_id) {
    if (watcher == NULL) {
        return;
    }
    GainMacWatcherObj *w = (__bridge GainMacWatcherObj *)watcher;
    if (w->watched_device == device_id) {
        return;
    }
    detach_device_listeners(w);
    if (device_id == kAudioObjectUnknown) {
        return;
    }
    w->watched_device = device_id;

    AudioObjectPropertyAddress virt_addr = {
        kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress scalar_addr = {
        kAudioDevicePropertyVolumeScalar,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress mute_addr = {
        kAudioDevicePropertyMute,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress sr_addr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress cfg_addr = {
        kAudioDevicePropertyStreamConfiguration,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };

    if (AudioObjectHasProperty(device_id, &virt_addr)) {
        AudioObjectAddPropertyListenerBlock(device_id, &virt_addr, w->queue, w->dev_vol_block);
    } else if (AudioObjectHasProperty(device_id, &scalar_addr)) {
        AudioObjectAddPropertyListenerBlock(device_id, &scalar_addr, w->queue, w->dev_scalar_block);
    }
    if (AudioObjectHasProperty(device_id, &mute_addr)) {
        AudioObjectAddPropertyListenerBlock(device_id, &mute_addr, w->queue, w->dev_mute_block);
    }
    AudioObjectAddPropertyListenerBlock(device_id, &sr_addr, w->queue, w->dev_sr_block);
    AudioObjectAddPropertyListenerBlock(device_id, &cfg_addr, w->queue, w->dev_cfg_block);
}

void gain_mac_watcher_set_processes(GainMacWatcher *watcher, const uint32_t *object_ids, size_t count) {
    if (watcher == NULL) {
        return;
    }
    GainMacWatcherObj *w = (__bridge GainMacWatcherObj *)watcher;
    detach_process_listeners(w);
    if (object_ids == NULL || count == 0) {
        return;
    }
    w->watched_procs = (AudioObjectID *)calloc(count, sizeof(AudioObjectID));
    if (w->watched_procs == NULL) {
        return;
    }
    memcpy(w->watched_procs, object_ids, count * sizeof(AudioObjectID));
    w->watched_proc_count = count;

    AudioObjectPropertyAddress run_addr = {
        kAudioProcessPropertyIsRunningOutput,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectPropertyAddress dev_addr = {
        kAudioProcessPropertyDevices,
        kAudioDevicePropertyScopeOutput,
        kAudioObjectPropertyElementMain,
    };
    for (size_t i = 0; i < count; i++) {
        AudioObjectAddPropertyListenerBlock(w->watched_procs[i], &run_addr, w->queue, w->proc_running_block);
        AudioObjectAddPropertyListenerBlock(w->watched_procs[i], &dev_addr, w->queue, w->proc_running_block);
    }
}

void gain_mac_watcher_destroy(GainMacWatcher *watcher) {
    if (watcher == NULL) {
        return;
    }
    @autoreleasepool {
        GainMacWatcherObj *w = CFBridgingRelease(watcher);
        atomic_store_explicit(&w->active, 0, memory_order_release);

        detach_process_listeners(w);
        detach_device_listeners(w);

        AudioObjectPropertyAddress def_addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectPropertyAddress sys_addr = {
            kAudioHardwarePropertyDefaultSystemOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectPropertyAddress proc_addr = {
            kAudioHardwarePropertyProcessObjectList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &def_addr, w->queue, w->default_dev_block);
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &sys_addr, w->queue, w->sys_dev_block);
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &proc_addr, w->queue, w->proc_list_block);

        // Drain any in-flight blocks on the serial queue before releasing watcher memory.
        dispatch_sync(w->queue, ^{});
    }
}

// =============================================================================
// Real-time CoreAudio Process Tap + Private Aggregate Device
// =============================================================================

typedef struct GainMacTapRtCtx {
    _Atomic float target_gain;
    float current_gain;
    float smooth_coeff;
    uint32_t tap_in_buf_start;
    uint32_t tap_in_buf_count;
} GainMacTapRtCtx;

@interface GainMacTapObj : NSObject {
@public
    uint64_t session_id;
    AudioObjectID tap_id;
    AudioDeviceID agg_device_id;
    AudioDeviceID output_device_id;
    AudioDeviceIOProcID io_proc_id;
    GainMacTapRtCtx *rt_ctx;
    CATapDescription *tap_desc;
}
@end

@implementation GainMacTapObj
@end

static inline void zero_output_buffers(AudioBufferList *out_data) {
    if (out_data == NULL) {
        return;
    }
    for (UInt32 i = 0; i < out_data->mNumberBuffers; i++) {
        if (out_data->mBuffers[i].mData != NULL && out_data->mBuffers[i].mDataByteSize > 0) {
            memset(out_data->mBuffers[i].mData, 0, out_data->mBuffers[i].mDataByteSize);
        }
    }
}

// Real-time safe IOProc: no locks, no heap allocations, no Objective-C calls.
static OSStatus gain_tap_io_proc(
    AudioObjectID inDevice,
    const AudioTimeStamp *inNow,
    const AudioBufferList *inInputData,
    const AudioTimeStamp *inInputTime,
    AudioBufferList *outOutputData,
    const AudioTimeStamp *inOutputTime,
    void *inClientData
) {
    (void)inDevice;
    (void)inNow;
    (void)inInputTime;
    (void)inOutputTime;

    if (outOutputData == NULL || outOutputData->mNumberBuffers == 0) {
        return noErr;
    }

    GainMacTapRtCtx *ctx = (GainMacTapRtCtx *)inClientData;
    if (ctx == NULL || inInputData == NULL || ctx->tap_in_buf_count == 0) {
        zero_output_buffers(outOutputData);
        return noErr;
    }

    uint32_t start = ctx->tap_in_buf_start;
    uint32_t tcount = ctx->tap_in_buf_count;
    if (start + tcount > inInputData->mNumberBuffers) {
        zero_output_buffers(outOutputData);
        return noErr;
    }

    const AudioBuffer *in0 = &inInputData->mBuffers[start];
    if (in0->mData == NULL || in0->mDataByteSize == 0) {
        zero_output_buffers(outOutputData);
        return noErr;
    }

    float target = atomic_load_explicit(&ctx->target_gain, memory_order_relaxed);
    float g = ctx->current_gain;
    float coeff = ctx->smooth_coeff;

    if (tcount == 1 && outOutputData->mNumberBuffers == 1) {
        AudioBuffer *out0 = &outOutputData->mBuffers[0];
        if (out0->mData == NULL || out0->mDataByteSize == 0) {
            return noErr;
        }
        uint32_t in_ch = in0->mNumberChannels > 0 ? in0->mNumberChannels : 1;
        uint32_t out_ch = out0->mNumberChannels > 0 ? out0->mNumberChannels : 1;
        uint32_t in_frames = in0->mDataByteSize / (uint32_t)(sizeof(float) * in_ch);
        uint32_t out_frames = out0->mDataByteSize / (uint32_t)(sizeof(float) * out_ch);
        uint32_t frames = in_frames < out_frames ? in_frames : out_frames;

        const float *src = (const float *)in0->mData;
        float *dst = (float *)out0->mData;

        if (in_ch == 2 && out_ch == 2) {
            for (uint32_t f = 0; f < frames; f++) {
                g += (target - g) * coeff;
                dst[f * 2] = src[f * 2] * g;
                dst[f * 2 + 1] = src[f * 2 + 1] * g;
            }
        } else if (in_ch == 2 && out_ch == 1) {
            for (uint32_t f = 0; f < frames; f++) {
                g += (target - g) * coeff;
                dst[f] = 0.5f * (src[f * 2] + src[f * 2 + 1]) * g;
            }
        } else if (in_ch == 1 && out_ch >= 2) {
            for (uint32_t f = 0; f < frames; f++) {
                g += (target - g) * coeff;
                float s = src[f] * g;
                dst[f * out_ch] = s;
                dst[f * out_ch + 1] = s;
                for (uint32_t c = 2; c < out_ch; c++) {
                    dst[f * out_ch + c] = 0.0f;
                }
            }
        } else {
            uint32_t copy_ch = in_ch < out_ch ? in_ch : out_ch;
            for (uint32_t f = 0; f < frames; f++) {
                g += (target - g) * coeff;
                for (uint32_t c = 0; c < copy_ch; c++) {
                    dst[f * out_ch + c] = src[f * in_ch + c] * g;
                }
                for (uint32_t c = copy_ch; c < out_ch; c++) {
                    dst[f * out_ch + c] = 0.0f;
                }
            }
        }

        if (frames < out_frames) {
            memset(dst + (size_t)frames * out_ch, 0, (size_t)(out_frames - frames) * out_ch * sizeof(float));
        }

        if (fabsf(target - g) < 1e-5f) {
            g = target;
        }
        ctx->current_gain = g;
        return noErr;
    }

    uint32_t in_frames = (tcount == 1)
        ? (in0->mDataByteSize / (uint32_t)(sizeof(float) * (in0->mNumberChannels > 0 ? in0->mNumberChannels : 1)))
        : (in0->mDataByteSize / (uint32_t)sizeof(float));

    const AudioBuffer *in1 = (tcount >= 2) ? &inInputData->mBuffers[start + 1] : NULL;
    if (in1 != NULL && (in1->mData == NULL || in1->mDataByteSize == 0)) {
        in1 = NULL;
    }

    if (outOutputData->mNumberBuffers == 1) {
        AudioBuffer *out0 = &outOutputData->mBuffers[0];
        if (out0->mData == NULL || out0->mDataByteSize == 0) {
            return noErr;
        }
        uint32_t out_ch = out0->mNumberChannels > 0 ? out0->mNumberChannels : 1;
        uint32_t out_frames = out0->mDataByteSize / (uint32_t)(sizeof(float) * out_ch);
        uint32_t frames = in_frames < out_frames ? in_frames : out_frames;

        const float *src_l = (const float *)in0->mData;
        const float *src_r = in1 ? (const float *)in1->mData : src_l;
        float *dst = (float *)out0->mData;

        for (uint32_t f = 0; f < frames; f++) {
            g += (target - g) * coeff;
            float l = src_l[f] * g;
            float r = src_r[f] * g;
            if (out_ch == 1) {
                dst[f] = 0.5f * (l + r);
            } else {
                dst[f * out_ch] = l;
                dst[f * out_ch + 1] = r;
                for (uint32_t c = 2; c < out_ch; c++) {
                    dst[f * out_ch + c] = 0.0f;
                }
            }
        }
        if (frames < out_frames) {
            memset(dst + (size_t)frames * out_ch, 0, (size_t)(out_frames - frames) * out_ch * sizeof(float));
        }
    } else {
        zero_output_buffers(outOutputData);
        AudioBuffer *out_l = &outOutputData->mBuffers[0];
        AudioBuffer *out_r = (outOutputData->mNumberBuffers >= 2) ? &outOutputData->mBuffers[1] : NULL;
        if (out_l->mData == NULL || out_l->mDataByteSize == 0) {
            return noErr;
        }
        uint32_t out_frames = out_l->mDataByteSize / (uint32_t)sizeof(float);
        uint32_t frames = in_frames < out_frames ? in_frames : out_frames;
        uint32_t in_ch0 = in0->mNumberChannels > 0 ? in0->mNumberChannels : 1;

        const float *src0 = (const float *)in0->mData;
        const float *src1 = in1 ? (const float *)in1->mData : NULL;
        float *dst_l = (float *)out_l->mData;
        float *dst_r = (out_r && out_r->mData) ? (float *)out_r->mData : NULL;

        for (uint32_t f = 0; f < frames; f++) {
            g += (target - g) * coeff;
            float l, r;
            if (tcount == 1) {
                l = src0[f * in_ch0];
                r = (in_ch0 >= 2) ? src0[f * in_ch0 + 1] : l;
            } else {
                l = src0[f];
                r = src1 ? src1[f] : l;
            }
            dst_l[f] = l * g;
            if (dst_r != NULL) {
                dst_r[f] = r * g;
            }
        }
    }

    if (fabsf(target - g) < 1e-5f) {
        g = target;
    }
    ctx->current_gain = g;
    return noErr;
}

static CATapDescription *make_tap_description(
    uint64_t session_id,
    const uint32_t *process_object_ids,
    size_t process_count,
    NSUUID *existing_uuid
) {
    NSMutableArray<NSNumber *> *procs = [NSMutableArray arrayWithCapacity:process_count];
    for (size_t i = 0; i < process_count; i++) {
        [procs addObject:@(process_object_ids[i])];
    }
    CATapDescription *desc = [[CATapDescription alloc] initStereoMixdownOfProcesses:procs];
    desc.name = [NSString stringWithFormat:@"GainMixer-%llu", session_id];
    desc.UUID = existing_uuid != nil ? existing_uuid : [NSUUID UUID];
    desc.privateTap = YES;
    desc.muteBehavior = CATapMutedWhenTapped;
    return desc;
}

GainMacTap *gain_mac_tap_create(
    uint64_t session_id,
    const uint32_t *process_object_ids,
    size_t process_count,
    uint32_t output_device_id,
    float initial_gain,
    uint8_t tap_auto_start,
    int32_t *out_status
) {
    if (out_status) *out_status = 0;
    if (process_object_ids == NULL || process_count == 0 || output_device_id == kAudioObjectUnknown) {
        if (out_status) *out_status = -50;
        return NULL;
    }

    @autoreleasepool {
        AudioDeviceID phys_output_id = resolve_physical_output_device(output_device_id);
        NSString *output_uid = get_cfstring_property(phys_output_id, kAudioDevicePropertyDeviceUID);
        if (output_uid == nil || output_uid.length == 0) {
            if (out_status) *out_status = kAudioHardwareBadDeviceError;
            return NULL;
        }

        uint32_t out_dev_in_bufs = get_input_buffer_count(phys_output_id);
        uint32_t out_dev_in_streams = get_input_stream_count(phys_output_id);

        CATapDescription *desc = make_tap_description(session_id, process_object_ids, process_count, nil);
        AudioObjectID tap_id = kAudioObjectUnknown;
        OSStatus st = AudioHardwareCreateProcessTap(desc, &tap_id);
        if (st != noErr || tap_id == kAudioObjectUnknown) {
            if (out_status) *out_status = st != noErr ? st : -1;
            return NULL;
        }

        NSString *tap_uid = get_cfstring_property(tap_id, kAudioTapPropertyUID);
        if (tap_uid == nil || tap_uid.length == 0) {
            tap_uid = desc.UUID.UUIDString;
        }

        NSString *agg_uid = [NSString stringWithFormat:@"com.gainmixer.agg.%@", [NSUUID UUID].UUIDString];
        NSDictionary *agg_dict = @{
            @kAudioAggregateDeviceNameKey: [NSString stringWithFormat:@"GainMixer-%llu", session_id],
            @kAudioAggregateDeviceUIDKey: agg_uid,
            @kAudioAggregateDeviceMainSubDeviceKey: output_uid,
            @kAudioAggregateDeviceIsPrivateKey: @(1),
            @kAudioAggregateDeviceIsStackedKey: @(0),
            @kAudioAggregateDeviceTapAutoStartKey: @(tap_auto_start ? 1 : 0),
            @kAudioAggregateDeviceSubDeviceListKey: @[
                @{
                    @kAudioSubDeviceUIDKey: output_uid,
                    @kAudioSubDeviceDriftCompensationKey: @(0),
                }
            ],
            @kAudioAggregateDeviceTapListKey: @[
                @{
                    @kAudioSubTapUIDKey: tap_uid,
                    @kAudioSubTapDriftCompensationKey: @(1),
                }
            ],
        };

        AudioDeviceID agg_id = kAudioObjectUnknown;
        st = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)agg_dict, &agg_id);
        if (st != noErr || agg_id == kAudioObjectUnknown) {
            AudioHardwareDestroyProcessTap(tap_id);
            if (out_status) *out_status = st != noErr ? st : -1;
            return NULL;
        }

        uint32_t agg_in_bufs = get_input_buffer_count(agg_id);
        uint32_t agg_in_streams = get_input_stream_count(agg_id);
        if (agg_in_bufs <= out_dev_in_bufs) {
            AudioHardwareDestroyAggregateDevice(agg_id);
            AudioHardwareDestroyProcessTap(tap_id);
            if (out_status) *out_status = kAudioHardwareBadStreamError;
            return NULL;
        }

        Float64 sample_rate = 48000.0;
        UInt32 sr_size = sizeof(sample_rate);
        AudioObjectPropertyAddress sr_addr = {
            .mSelector = kAudioDevicePropertyNominalSampleRate,
            .mScope = kAudioObjectPropertyScopeGlobal,
            .mElement = kAudioObjectPropertyElementMain,
        };
        AudioObjectGetPropertyData(agg_id, &sr_addr, 0, NULL, &sr_size, &sample_rate);
        if (sample_rate < 8000.0) {
            sample_rate = 48000.0;
        }

        GainMacTapRtCtx *rt_ctx = (GainMacTapRtCtx *)calloc(1, sizeof(GainMacTapRtCtx));
        if (rt_ctx == NULL) {
            AudioHardwareDestroyAggregateDevice(agg_id);
            AudioHardwareDestroyProcessTap(tap_id);
            if (out_status) *out_status = -108;
            return NULL;
        }
        float clamped = fminf(fmaxf(initial_gain, 0.0f), 1.0f);
        atomic_init(&rt_ctx->target_gain, clamped);
        rt_ctx->current_gain = clamped;
        rt_ctx->smooth_coeff = 1.0f - expf(-1.0f / (float)(0.015 * sample_rate));
        rt_ctx->tap_in_buf_start = out_dev_in_bufs;
        rt_ctx->tap_in_buf_count = agg_in_bufs - out_dev_in_bufs;

        AudioDeviceIOProcID io_proc_id = NULL;
        st = AudioDeviceCreateIOProcID(agg_id, gain_tap_io_proc, rt_ctx, &io_proc_id);
        if (st != noErr || io_proc_id == NULL) {
            free(rt_ctx);
            AudioHardwareDestroyAggregateDevice(agg_id);
            AudioHardwareDestroyProcessTap(tap_id);
            if (out_status) *out_status = st != noErr ? st : -1;
            return NULL;
        }

        // Disable microphone/input streams belonging to the output sub-device so we
        // never activate the headset mic or trigger Bluetooth HFP downgrade.
        if (out_dev_in_streams > 0 && agg_in_streams > out_dev_in_streams) {
            size_t usage_size = offsetof(AudioHardwareIOProcStreamUsage, mStreamIsOn)
                + (size_t)agg_in_streams * sizeof(UInt32);
            AudioHardwareIOProcStreamUsage *usage = (AudioHardwareIOProcStreamUsage *)calloc(1, usage_size);
            if (usage != NULL) {
                usage->mIOProc = (void *)io_proc_id;
                usage->mNumberStreams = agg_in_streams;
                for (uint32_t s = 0; s < agg_in_streams; s++) {
                    usage->mStreamIsOn[s] = (s < out_dev_in_streams) ? 0 : 1;
                }
                AudioObjectPropertyAddress suse_addr = {
                    .mSelector = kAudioDevicePropertyIOProcStreamUsage,
                    .mScope = kAudioDevicePropertyScopeInput,
                    .mElement = kAudioObjectPropertyElementMain,
                };
                AudioObjectSetPropertyData(agg_id, &suse_addr, 0, NULL, (UInt32)usage_size, usage);
                free(usage);
            }
        }

        st = AudioDeviceStart(agg_id, io_proc_id);
        if (st != noErr) {
            AudioDeviceDestroyIOProcID(agg_id, io_proc_id);
            free(rt_ctx);
            AudioHardwareDestroyAggregateDevice(agg_id);
            AudioHardwareDestroyProcessTap(tap_id);
            if (out_status) *out_status = st;
            return NULL;
        }

        GainMacTapObj *tap = [[GainMacTapObj alloc] init];
        tap->session_id = session_id;
        tap->tap_id = tap_id;
        tap->agg_device_id = agg_id;
        tap->output_device_id = output_device_id;
        tap->io_proc_id = io_proc_id;
        tap->rt_ctx = rt_ctx;
        tap->tap_desc = desc;
        return (GainMacTap *)CFBridgingRetain(tap);
    }
}

int32_t gain_mac_tap_update_processes(
    GainMacTap *tap,
    const uint32_t *process_object_ids,
    size_t process_count
) {
    if (tap == NULL || process_object_ids == NULL || process_count == 0) {
        return -50;
    }
    @autoreleasepool {
        GainMacTapObj *t = (__bridge GainMacTapObj *)tap;
        CATapDescription *new_desc = make_tap_description(
            t->session_id,
            process_object_ids,
            process_count,
            t->tap_desc.UUID
        );
        AudioObjectPropertyAddress desc_addr = {
            .mSelector = kAudioTapPropertyDescription,
            .mScope = kAudioObjectPropertyScopeGlobal,
            .mElement = kAudioObjectPropertyElementMain,
        };
        CATapDescription * __unsafe_unretained desc_ptr = new_desc;
        OSStatus st = AudioObjectSetPropertyData(
            t->tap_id,
            &desc_addr,
            0,
            NULL,
            sizeof(desc_ptr),
            &desc_ptr
        );
        if (st == noErr) {
            t->tap_desc = new_desc;
        }
        return st;
    }
}

void gain_mac_tap_set_gain(GainMacTap *tap, float gain) {
    if (tap == NULL) {
        return;
    }
    GainMacTapObj *t = (__bridge GainMacTapObj *)tap;
    if (t->rt_ctx == NULL) {
        return;
    }
    float clamped = fminf(fmaxf(gain, 0.0f), 1.0f);
    atomic_store_explicit(&t->rt_ctx->target_gain, clamped, memory_order_relaxed);
}

uint32_t gain_mac_tap_output_device(const GainMacTap *tap) {
    if (tap == NULL) {
        return kAudioObjectUnknown;
    }
    GainMacTapObj *t = (__bridge GainMacTapObj *)tap;
    return t->output_device_id;
}

uint32_t gain_mac_tap_aggregate_device_id(const GainMacTap *tap) {
    if (tap == NULL) {
        return kAudioObjectUnknown;
    }
    GainMacTapObj *t = (__bridge GainMacTapObj *)tap;
    return t->agg_device_id;
}

void gain_mac_tap_destroy(GainMacTap *tap) {
    if (tap == NULL) {
        return;
    }
    @autoreleasepool {
        GainMacTapObj *t = CFBridgingRelease(tap);
        if (t->agg_device_id != kAudioObjectUnknown && t->io_proc_id != NULL) {
            AudioDeviceStop(t->agg_device_id, t->io_proc_id);
            AudioDeviceDestroyIOProcID(t->agg_device_id, t->io_proc_id);
        }
        if (t->agg_device_id != kAudioObjectUnknown) {
            AudioHardwareDestroyAggregateDevice(t->agg_device_id);
        }
        if (t->tap_id != kAudioObjectUnknown) {
            AudioHardwareDestroyProcessTap(t->tap_id);
        }
        free(t->rt_ctx);
        t->rt_ctx = NULL;
        t->tap_desc = nil;
    }
}

void gain_mac_activate_app(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp activate];
    });
}
