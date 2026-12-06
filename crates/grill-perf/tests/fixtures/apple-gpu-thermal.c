// SPDX-License-Identifier: Apache-2.0
// Exercise the probe's HID service loop with synthetic services on macOS.
#define main probe_main
#define IOHIDServiceClientCopyProperty fixture_property
#define IOHIDServiceClientCopyEvent fixture_event
#define IOHIDEventGetFloatValue fixture_temperature
#include "../../../../tools/apple-gpu-thermal.c"
#undef main

#include <assert.h>

static double temperatures[2];
static int missing_event;

CFTypeRef fixture_property(CFTypeRef service, CFStringRef key) {
    assert(CFEqual(key, CFSTR("Product")));
    return CFRetain(service);
}

static int die_index(CFTypeRef service) {
    return CFEqual(service, CFSTR("PMU tdie1")) ? 0 : 1;
}

CFTypeRef fixture_event(CFTypeRef service, int64_t type, int32_t options, int64_t timeout) {
    assert(type == 15 && options == 0 && timeout == 0);
    return die_index(service) == missing_event ? NULL : CFRetain(service);
}

double fixture_temperature(CFTypeRef event, int32_t field) {
    assert(field == (15 << 16));
    return temperatures[die_index(event)];
}

int main(void) {
    const void *names[] = {CFSTR("PMU tdie1"), CFSTR("PMU tdie2")};
    CFArrayRef dies = CFArrayCreate(NULL, names, 2, &kCFTypeArrayCallBacks);
    temperatures[0] = 70;
    temperatures[1] = 85;
    missing_event = -1;
    assert(hottest_die_in(dies) == 85);
    for (int i = 0; i < 2; i++) {
        missing_event = i;
        assert(isnan(hottest_die_in(dies)));
    }
    missing_event = -1;
    temperatures[1] = NAN;
    assert(isnan(hottest_die_in(dies)));
    temperatures[1] = 0;
    assert(isnan(hottest_die_in(dies)));
    CFRelease(dies);
    return 0;
}
