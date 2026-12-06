// SPDX-License-Identifier: Apache-2.0
// IOReport/HID probe adapted from LazyLocalLLM/mac-gpu-thermal-cap, tools/sensors.c.
// Read-only Apple Silicon thermal probe for grill-perf's --thermal-sensor-cmd.
// Each invocation takes one snapshot. The guard compares successive cumulative
// residencies, so a short cap between polls is observable on the next poll.
#include <CoreFoundation/CoreFoundation.h>
#include <inttypes.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

// Private Apple interfaces available on supported systems. An unavailable
// interface is a sensor error; it must never be interpreted as an uncapped GPU.
extern CFDictionaryRef IOReportCopyChannelsInGroup(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t);
extern CFTypeRef IOReportCreateSubscription(void *, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t, CFTypeRef);
extern CFDictionaryRef IOReportCreateSamples(CFTypeRef, CFMutableDictionaryRef, CFTypeRef);
extern CFStringRef IOReportChannelGetChannelName(CFDictionaryRef);
extern int32_t IOReportStateGetCount(CFDictionaryRef);
extern CFStringRef IOReportStateGetNameForIndex(CFDictionaryRef, int32_t);
extern int64_t IOReportStateGetResidency(CFDictionaryRef, int32_t);
extern int32_t IOReportChannelGetFormat(CFDictionaryRef);
extern CFTypeRef IOHIDEventSystemClientCreate(CFAllocatorRef);
extern int IOHIDEventSystemClientSetMatching(CFTypeRef, CFDictionaryRef);
extern CFArrayRef IOHIDEventSystemClientCopyServices(CFTypeRef);
extern CFTypeRef IOHIDServiceClientCopyProperty(CFTypeRef, CFStringRef);
extern CFTypeRef IOHIDServiceClientCopyEvent(CFTypeRef, int64_t, int32_t, int64_t);
extern double IOHIDEventGetFloatValue(CFTypeRef, int32_t);

static bool state_ticks(CFDictionaryRef channel, uint64_t *capped, uint64_t *uncapped) {
    if (IOReportChannelGetFormat(channel) != 2) return false;
    bool saw_clear = false, saw_cap_state = false;
    int32_t count = IOReportStateGetCount(channel);
    for (int32_t i = 0; i < count; i++) {
        CFStringRef name = IOReportStateGetNameForIndex(channel, i);
        int64_t ticks = IOReportStateGetResidency(channel, i);
        if (!name || ticks < 0) return false;
        if (CFEqual(name, CFSTR("OFF")) || CFEqual(name, CFSTR("NO_CLTM"))) {
            if (CFEqual(name, CFSTR("NO_CLTM"))) {
                if (saw_clear) return false;
                saw_clear = true;
            }
            if (UINT64_MAX - *uncapped < (uint64_t)ticks) return false;
            *uncapped += (uint64_t)ticks;
        } else {
            char label[32];
            if (!CFStringGetCString(name, label, sizeof(label), kCFStringEncodingUTF8)
                || label[0] != 'P' || !label[1]) return false;
            for (const char *p = label + 1; *p; p++)
                if (*p < '0' || *p > '9') return false;
            if (UINT64_MAX - *capped < (uint64_t)ticks) return false;
            *capped += (uint64_t)ticks;
            saw_cap_state = true;
        }
    }
    return saw_clear && saw_cap_state;
}

static bool gpu_cltm(uint64_t *capped, uint64_t *uncapped) {
    CFDictionaryRef available = IOReportCopyChannelsInGroup(CFSTR("GPU Stats"),
        CFSTR("CLTM-induced GPU Performance States"), 0, 0, 0);
    if (!available) return false;
    CFMutableDictionaryRef desired = CFDictionaryCreateMutableCopy(NULL, 0, available);
    CFRelease(available);
    if (!desired) return false;
    CFMutableDictionaryRef subscribed = NULL;
    CFTypeRef subscription = IOReportCreateSubscription(NULL, desired, &subscribed, 0, NULL);
    CFDictionaryRef sample = subscription && subscribed
        ? IOReportCreateSamples(subscription, subscribed, NULL) : NULL;
    CFArrayRef channels = sample ? CFDictionaryGetValue(sample, CFSTR("IOReportChannels")) : NULL;
    bool ok = false;
    if (channels && CFGetTypeID(channels) == CFArrayGetTypeID()) {
        for (CFIndex i = 0; i < CFArrayGetCount(channels); i++) {
            CFDictionaryRef channel = CFArrayGetValueAtIndex(channels, i);
            CFStringRef name = IOReportChannelGetChannelName(channel);
            if (!name || !CFEqual(name, CFSTR("GPU_CLTM"))) continue;
            // Ambiguous duplicate channels cannot form a stable counter series.
            if (ok || !state_ticks(channel, capped, uncapped)) { ok = false; break; }
            ok = true;
        }
    }
    if (sample) CFRelease(sample);
    if (subscribed) CFRelease(subscribed);
    if (subscription) CFRelease(subscription);
    CFRelease(desired);
    return ok;
}

static double hottest_die_in(CFArrayRef services) {
    double hottest = NAN;
    for (CFIndex i = 0; services && i < CFArrayGetCount(services); i++) {
        CFTypeRef service = CFArrayGetValueAtIndex(services, i);
        CFTypeRef name = IOHIDServiceClientCopyProperty(service, CFSTR("Product"));
        bool die = name && CFGetTypeID(name) == CFStringGetTypeID()
            && CFStringHasPrefix(name, CFSTR("PMU tdie"));
        if (name) CFRelease(name);
        if (!die) continue;
        const int temperature_event = 15;
        CFTypeRef event = IOHIDServiceClientCopyEvent(service, temperature_event, 0, 0);
        if (!event) return NAN;
        double value = IOHIDEventGetFloatValue(event, temperature_event << 16);
        CFRelease(event);
        if (!isfinite(value) || value <= 0 || value > 150) return NAN;
        hottest = fmax(hottest, value);
    }
    return hottest;
}

static double hottest_die(void) {
    CFTypeRef client = IOHIDEventSystemClientCreate(kCFAllocatorDefault);
    if (!client) return NAN;
    int page = 0xff00, usage = 5;
    CFNumberRef page_num = CFNumberCreate(NULL, kCFNumberIntType, &page);
    CFNumberRef usage_num = CFNumberCreate(NULL, kCFNumberIntType, &usage);
    const void *keys[] = {CFSTR("PrimaryUsagePage"), CFSTR("PrimaryUsage")};
    const void *values[] = {page_num, usage_num};
    CFDictionaryRef matching = page_num && usage_num
        ? CFDictionaryCreate(NULL, keys, values, 2,
            &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks) : NULL;
    CFArrayRef services = NULL;
    if (matching) {
        IOHIDEventSystemClientSetMatching(client, matching);
        services = IOHIDEventSystemClientCopyServices(client);
    }
    double hottest = hottest_die_in(services);
    if (services) CFRelease(services);
    if (matching) CFRelease(matching);
    if (page_num) CFRelease(page_num);
    if (usage_num) CFRelease(usage_num);
    CFRelease(client);
    return hottest;
}

int main(void) {
    uint64_t capped = 0, uncapped = 0;
    bool have_counters = gpu_cltm(&capped, &uncapped);
    double temperature = hottest_die();
    if (!isfinite(temperature)) {
        fputs("PMU die temperature unavailable\n", stderr);
        return 1;
    }
    if (!have_counters) {
        // Keep a valid temperature available to a guard running fail-open.
        printf("{\"temperature_c\":%.3f,\"gpu_cltm\":null}\n", temperature);
        return 0;
    }
    printf("{\"temperature_c\":%.3f,\"gpu_cltm\":{\"capped_ticks\":%" PRIu64
           ",\"uncapped_ticks\":%" PRIu64 "}}\n", temperature, capped, uncapped);
    return 0;
}
