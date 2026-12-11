// Plays the Mac's sound server to NidaAudio.driver: loads the bundle the way
// the server does (a CFPlugIn, its factory found through Info.plist), then
// asks every object for every property and runs the sound calls, checking
// what comes back. Nothing is installed and no sound is made.
//   host_test <path to NidaAudio.driver>
// Prints "every check passed" and exits 0, or the checks that failed and 1.

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed = 0;
static int checks = 0;
#define CHECK(what, ...)                         \
    do {                                         \
        checks++;                                \
        if (!(what)) {                           \
            failed++;                            \
            printf("FAILED (line %d): ", __LINE__); \
            printf(__VA_ARGS__);                 \
            printf("\n");                        \
        }                                        \
    } while (0)

static AudioServerPlugInDriverRef driver;
#define D (*driver)

// ------------------------------------------------------------ a host that listens

static OSStatus host_changed(AudioServerPlugInHostRef host, AudioObjectID object, UInt32 count,
                             const AudioObjectPropertyAddress* addresses) {
    (void)host, (void)object, (void)count, (void)addresses;
    return 0;
}
static OSStatus host_copy(AudioServerPlugInHostRef host, CFStringRef key, CFPropertyListRef* out) {
    (void)host, (void)key;
    *out = NULL;
    return 0;
}
static OSStatus host_write(AudioServerPlugInHostRef host, CFStringRef key, CFPropertyListRef data) {
    (void)host, (void)key, (void)data;
    return 0;
}
static OSStatus host_delete(AudioServerPlugInHostRef host, CFStringRef key) {
    (void)host, (void)key;
    return 0;
}
static OSStatus host_request(AudioServerPlugInHostRef host, AudioObjectID device, UInt64 action,
                             void* info) {
    (void)host, (void)device, (void)action, (void)info;
    return 0;
}
static const AudioServerPlugInHostInterface the_host = {
    host_changed, host_copy, host_write, host_delete, host_request,
};

// ------------------------------------------------------------ asking

static AudioObjectPropertyAddress address(AudioObjectPropertySelector selector,
                                          AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress a = {selector, scope, kAudioObjectPropertyElementMain};
    return a;
}

static OSStatus get(AudioObjectID object, AudioObjectPropertySelector selector,
                    AudioObjectPropertyScope scope, void* out, UInt32 room, UInt32* size) {
    AudioObjectPropertyAddress a = address(selector, scope);
    return D->GetPropertyData(driver, object, 0, &a, 0, NULL, room, size, out);
}

static UInt32 number(AudioObjectID object, AudioObjectPropertySelector selector,
                     AudioObjectPropertyScope scope) {
    UInt32 value = 0xDEAD, size = 0;
    OSStatus status = get(object, selector, scope, &value, sizeof(value), &size);
    CHECK(status == 0 && size == sizeof(value), "object %u '%.4s': status %d, %u bytes", object,
          (const char*)&selector, (int)status, size);
    return value;
}

static void text(AudioObjectID object, AudioObjectPropertySelector selector, char* out,
                 size_t room) {
    CFStringRef value = NULL;
    UInt32 size = 0;
    out[0] = 0;
    OSStatus status =
        get(object, selector, kAudioObjectPropertyScopeGlobal, &value, sizeof(value), &size);
    CHECK(status == 0 && size == sizeof(value) && value != NULL, "object %u: a string", object);
    if (value != NULL) {
        CFStringGetCString(value, out, (CFIndex)room, kCFStringEncodingUTF8);
        CFRelease(value);
    }
}

static const AudioObjectPropertySelector selectors[] = {
    kAudioObjectPropertyBaseClass, kAudioObjectPropertyClass, kAudioObjectPropertyOwner,
    kAudioObjectPropertyName, kAudioObjectPropertyModelName, kAudioObjectPropertyManufacturer,
    kAudioObjectPropertyElementName, kAudioObjectPropertyOwnedObjects,
    kAudioObjectPropertyIdentify, kAudioObjectPropertySerialNumber,
    kAudioObjectPropertyFirmwareVersion, kAudioObjectPropertyControlList,
    kAudioObjectPropertyCustomPropertyInfoList,
    kAudioPlugInPropertyBundleID, kAudioPlugInPropertyDeviceList,
    kAudioPlugInPropertyTranslateUIDToDevice, kAudioPlugInPropertyBoxList,
    kAudioPlugInPropertyTranslateUIDToBox, kAudioPlugInPropertyClockDeviceList,
    kAudioPlugInPropertyTranslateUIDToClockDevice, kAudioPlugInPropertyResourceBundle,
    kAudioDevicePropertyConfigurationApplication, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyModelUID, kAudioDevicePropertyTransportType,
    kAudioDevicePropertyRelatedDevices, kAudioDevicePropertyClockDomain,
    kAudioDevicePropertyDeviceIsAlive, kAudioDevicePropertyDeviceIsRunning,
    kAudioDevicePropertyDeviceCanBeDefaultDevice,
    kAudioDevicePropertyDeviceCanBeDefaultSystemDevice, kAudioDevicePropertyLatency,
    kAudioDevicePropertyStreams, kAudioDevicePropertySafetyOffset,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyAvailableNominalSampleRates,
    kAudioDevicePropertyIcon, kAudioDevicePropertyIsHidden,
    kAudioDevicePropertyPreferredChannelsForStereo, kAudioDevicePropertyPreferredChannelLayout,
    kAudioDevicePropertyZeroTimeStampPeriod, kAudioDevicePropertyClockAlgorithm,
    kAudioDevicePropertyClockIsStable,
    kAudioStreamPropertyIsActive, kAudioStreamPropertyDirection, kAudioStreamPropertyTerminalType,
    kAudioStreamPropertyStartingChannel, kAudioStreamPropertyLatency,
    kAudioStreamPropertyVirtualFormat, kAudioStreamPropertyAvailableVirtualFormats,
    kAudioStreamPropertyPhysicalFormat, kAudioStreamPropertyAvailablePhysicalFormats,
    'zzzz',
};
#define SELECTORS (sizeof(selectors) / sizeof(selectors[0]))

static int is_a_list(AudioObjectPropertySelector s) {
    return s == kAudioObjectPropertyOwnedObjects || s == kAudioObjectPropertyControlList ||
           s == kAudioPlugInPropertyDeviceList || s == kAudioDevicePropertyRelatedDevices ||
           s == kAudioDevicePropertyStreams ||
           s == kAudioDevicePropertyAvailableNominalSampleRates ||
           s == kAudioStreamPropertyAvailableVirtualFormats ||
           s == kAudioStreamPropertyAvailablePhysicalFormats;
}
static int is_a_string(AudioObjectPropertySelector s) {
    return s == kAudioObjectPropertyName || s == kAudioObjectPropertyManufacturer ||
           s == kAudioDevicePropertyDeviceUID || s == kAudioDevicePropertyModelUID ||
           s == kAudioPlugInPropertyResourceBundle;
}

// The three questions about a property must agree, for every object (and for
// objects that are not there), every property and every scope.
static void the_three_questions_agree(void) {
    const AudioObjectPropertyScope scopes[] = {kAudioObjectPropertyScopeGlobal,
                                               kAudioObjectPropertyScopeInput,
                                               kAudioObjectPropertyScopeOutput};
    int there = 0;
    for (AudioObjectID object = 0; object <= 12; object++) {
        for (size_t s = 0; s < SELECTORS; s++) {
            for (int sc = 0; sc < 3; sc++) {
                AudioObjectPropertyAddress a = address(selectors[s], scopes[sc]);
                const char* name = (const char*)&selectors[s];
                Boolean has = D->HasProperty(driver, object, 0, &a);
                UInt32 size = 0xFFFF;
                OSStatus sized = D->GetPropertyDataSize(driver, object, 0, &a, 0, NULL, &size);
                UInt8 data[512];
                memset(data, 0xA5, sizeof(data));
                UInt32 got = 0;
                Boolean settable = 2;
                OSStatus can = D->IsPropertySettable(driver, object, 0, &a, &settable);
                if (!has) {
                    CHECK(sized != 0, "object %u '%.4s': not there, yet it has a size", object, name);
                    OSStatus status =
                        D->GetPropertyData(driver, object, 0, &a, 0, NULL, sizeof(data), &got, data);
                    CHECK(status != 0, "object %u '%.4s': not there, yet it is given", object, name);
                    CHECK(can != 0, "object %u '%.4s': not there, yet settable is known", object, name);
                    if (object == 0 || object >= 8) {
                        CHECK(sized == kAudioHardwareBadObjectError, "object %u is not an object",
                              object);
                    } else {
                        CHECK(sized == kAudioHardwareUnknownPropertyError,
                              "object %u '%.4s': status %d for an unknown property", object, name,
                              (int)sized);
                    }
                    continue;
                }
                there++;
                CHECK(sized == 0 && size <= sizeof(data), "object %u '%.4s': size status %d, %u",
                      object, name, (int)sized, size);
                CHECK(can == 0 && settable <= 1, "object %u '%.4s': settable?", object, name);
                OSStatus status =
                    D->GetPropertyData(driver, object, 0, &a, 0, NULL, size, &got, data);
                // TranslateUIDToDevice needs its qualifier; asked without one it says so.
                if (selectors[s] == kAudioPlugInPropertyTranslateUIDToDevice) {
                    CHECK(status == kAudioHardwareBadPropertySizeError,
                          "a UID translated without a UID: %d", (int)status);
                    continue;
                }
                CHECK(status == 0 && got == size, "object %u '%.4s': given %u of %u, status %d",
                      object, name, got, size, (int)status);
                for (UInt32 n = size; n < sizeof(data); n++) {
                    if (data[n] != 0xA5) {
                        CHECK(0, "object %u '%.4s': wrote past its size", object, name);
                        break;
                    }
                }
                if (is_a_string(selectors[s]) && status == 0) {
                    CFStringRef string;
                    memcpy(&string, data, sizeof(string));
                    CHECK(string != NULL && CFGetTypeID(string) == CFStringGetTypeID(),
                          "object %u '%.4s': a string", object, name);
                    if (string != NULL) {
                        CFRelease(string);
                    }
                }
                if (size > 0 && !is_a_list(selectors[s])) {
                    // A fixed value does not fit in less.
                    status = D->GetPropertyData(driver, object, 0, &a, 0, NULL, size - 1, &got, data);
                    CHECK(status == kAudioHardwareBadPropertySizeError,
                          "object %u '%.4s': given into too little room (%d)", object, name,
                          (int)status);
                }
                if (size > 0 && is_a_list(selectors[s])) {
                    // A list gives the whole items that fit.
                    memset(data, 0xA5, sizeof(data));
                    status = D->GetPropertyData(driver, object, 0, &a, 0, NULL, size - 1, &got, data);
                    CHECK(status == 0 && got < size, "object %u '%.4s': a list cut short", object,
                          name);
                    CHECK(data[got] == 0xA5, "object %u '%.4s': a list wrote past the room", object,
                          name);
                }
                if (!settable) {
                    status = D->SetPropertyData(driver, object, 0, &a, 0, NULL, size, data);
                    CHECK(status == kAudioHardwareUnsupportedOperationError,
                          "object %u '%.4s': set though it cannot be (%d)", object, name,
                          (int)status);
                }
            }
        }
    }
    CHECK(there > 150, "only %d properties are there", there);
}

static AudioStreamBasicDescription format_of(AudioObjectID stream,
                                             AudioObjectPropertySelector which) {
    AudioStreamBasicDescription format;
    memset(&format, 0, sizeof(format));
    UInt32 size = 0;
    OSStatus status =
        get(stream, which, kAudioObjectPropertyScopeGlobal, &format, sizeof(format), &size);
    CHECK(status == 0 && size == sizeof(format), "a format");
    return format;
}

static AudioObjectID device_ids[2];
static AudioObjectID in_stream[2], out_stream[2];

// Two devices, each a microphone the Mac may follow and never its output,
// each with one stream in and one out at 48 kHz, two channels of float.
static void the_devices_are_as_said(void) {
    UInt32 size = 0;
    AudioObjectID list[8];
    OSStatus status = get(kAudioObjectPlugInObject, kAudioPlugInPropertyDeviceList,
                          kAudioObjectPropertyScopeGlobal, list, sizeof(list), &size);
    CHECK(status == 0 && size == 2 * sizeof(AudioObjectID), "two devices (%u bytes)", size);
    device_ids[0] = list[0];
    device_ids[1] = list[1];
    CHECK(number(kAudioObjectPlugInObject, kAudioObjectPropertyClass,
                 kAudioObjectPropertyScopeGlobal) == kAudioPlugInClassID, "the plug-in's class");
    const char* names[2] = {"Nida Audio", "Nida Audio 2"};
    char uids[2][128];
    for (int n = 0; n < 2; n++) {
        AudioObjectID device = device_ids[n];
        char name[128];
        text(device, kAudioObjectPropertyName, name, sizeof(name));
        CHECK(strcmp(name, names[n]) == 0, "device %d is called \"%s\"", n, name);
        text(device, kAudioDevicePropertyDeviceUID, uids[n], sizeof(uids[n]));
        CHECK(number(device, kAudioObjectPropertyClass, kAudioObjectPropertyScopeGlobal) ==
                  kAudioDeviceClassID, "a device's class");
        CHECK(number(device, kAudioObjectPropertyOwner, kAudioObjectPropertyScopeGlobal) ==
                  kAudioObjectPlugInObject, "a device's owner");
        CHECK(number(device, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal) ==
                  kAudioDeviceTransportTypeVirtual, "virtual");
        CHECK(number(device, kAudioDevicePropertyDeviceCanBeDefaultDevice,
                     kAudioObjectPropertyScopeInput) == 1, "the Mac may take it as its input");
        CHECK(number(device, kAudioDevicePropertyDeviceCanBeDefaultDevice,
                     kAudioObjectPropertyScopeOutput) == 0, "never as its output");
        CHECK(number(device, kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
                     kAudioObjectPropertyScopeOutput) == 0, "nor for its alert sounds");
        CHECK(number(device, kAudioDevicePropertyIsHidden, kAudioObjectPropertyScopeGlobal) == 0,
              "not hidden");
        CHECK(number(device, kAudioDevicePropertyDeviceIsRunning,
                     kAudioObjectPropertyScopeGlobal) == 0, "not running yet");
        CHECK(number(device, kAudioDevicePropertyZeroTimeStampPeriod,
                     kAudioObjectPropertyScopeGlobal) == 16384, "the clock's period");
        Float64 rate = 0;
        status = get(device, kAudioDevicePropertyNominalSampleRate,
                     kAudioObjectPropertyScopeGlobal, &rate, sizeof(rate), &size);
        CHECK(status == 0 && rate == 48000.0, "48 kHz");

        // The UID leads back to the device.
        CFStringRef uid = CFStringCreateWithCString(NULL, uids[n], kCFStringEncodingUTF8);
        AudioObjectPropertyAddress a = address(kAudioPlugInPropertyTranslateUIDToDevice,
                                               kAudioObjectPropertyScopeGlobal);
        AudioObjectID found = 0;
        status = D->GetPropertyData(driver, kAudioObjectPlugInObject, 0, &a, sizeof(uid), &uid,
                                    sizeof(found), &size, &found);
        CHECK(status == 0 && found == device, "the UID \"%s\" leads to %u", uids[n], found);
        CFRelease(uid);

        AudioObjectID streams[4];
        status = get(device, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeGlobal, streams,
                     sizeof(streams), &size);
        CHECK(status == 0 && size == 2 * sizeof(AudioObjectID), "two streams");
        status = get(device, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput,
                     &in_stream[n], sizeof(AudioObjectID), &size);
        CHECK(status == 0 && size == sizeof(AudioObjectID), "one stream in");
        status = get(device, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput,
                     &out_stream[n], sizeof(AudioObjectID), &size);
        CHECK(status == 0 && size == sizeof(AudioObjectID), "one stream out");
        CHECK(in_stream[n] != out_stream[n], "two different streams");
        CHECK(number(in_stream[n], kAudioStreamPropertyDirection,
                     kAudioObjectPropertyScopeGlobal) == 1, "the input is an input");
        CHECK(number(out_stream[n], kAudioStreamPropertyDirection,
                     kAudioObjectPropertyScopeGlobal) == 0, "the output is an output");
        CHECK(number(in_stream[n], kAudioStreamPropertyTerminalType,
                     kAudioObjectPropertyScopeGlobal) == kAudioStreamTerminalTypeMicrophone,
              "the input is a microphone");
        const AudioObjectID both[2] = {in_stream[n], out_stream[n]};
        for (int s = 0; s < 2; s++) {
            CHECK(number(both[s], kAudioObjectPropertyOwner, kAudioObjectPropertyScopeGlobal) ==
                      device, "a stream's owner");
            CHECK(number(both[s], kAudioObjectPropertyClass, kAudioObjectPropertyScopeGlobal) ==
                      kAudioStreamClassID, "a stream's class");
            AudioStreamBasicDescription f = format_of(both[s], kAudioStreamPropertyVirtualFormat);
            AudioStreamBasicDescription p = format_of(both[s], kAudioStreamPropertyPhysicalFormat);
            CHECK(memcmp(&f, &p, sizeof(f)) == 0, "one format, virtual and physical");
            CHECK(f.mSampleRate == 48000.0 && f.mFormatID == kAudioFormatLinearPCM &&
                      (f.mFormatFlags & kAudioFormatFlagIsFloat) && f.mChannelsPerFrame == 2 &&
                      f.mBitsPerChannel == 32 && f.mBytesPerFrame == 8 &&
                      !(f.mFormatFlags & kAudioFormatFlagIsNonInterleaved),
                  "48 kHz, two channels of float, interleaved");
            AudioStreamRangedDescription ranged[2];
            status = get(both[s], kAudioStreamPropertyAvailableVirtualFormats,
                         kAudioObjectPropertyScopeGlobal, ranged, sizeof(ranged), &size);
            CHECK(status == 0 && size == sizeof(ranged[0]) &&
                      memcmp(&ranged[0].mFormat, &f, sizeof(f)) == 0, "the one format offered");

            // Set to what it is: yes. To anything else: no.
            AudioObjectPropertyAddress fa =
                address(kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal);
            CHECK(D->SetPropertyData(driver, both[s], 0, &fa, 0, NULL, sizeof(f), &f) == 0,
                  "the format set to itself");
            AudioStreamBasicDescription other = f;
            other.mSampleRate = 44100.0;
            CHECK(D->SetPropertyData(driver, both[s], 0, &fa, 0, NULL, sizeof(other), &other) ==
                      kAudioDeviceUnsupportedFormatError, "another format refused");
        }
        AudioObjectPropertyAddress ra =
            address(kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal);
        Float64 same = 48000.0, other = 44100.0;
        CHECK(D->SetPropertyData(driver, device, 0, &ra, 0, NULL, sizeof(same), &same) == 0,
              "the rate set to itself");
        CHECK(D->SetPropertyData(driver, device, 0, &ra, 0, NULL, sizeof(other), &other) != 0,
              "another rate refused");

        // Owned objects, asked by class.
        AudioObjectPropertyAddress oa =
            address(kAudioObjectPropertyOwnedObjects, kAudioObjectPropertyScopeGlobal);
        AudioClassID wanted = kAudioStreamClassID;
        status = D->GetPropertyData(driver, device, 0, &oa, sizeof(wanted), &wanted,
                                    sizeof(streams), &size, streams);
        CHECK(status == 0 && size == 2 * sizeof(AudioObjectID), "its streams, asked by class");
        wanted = kAudioControlClassID;
        status = D->GetPropertyData(driver, device, 0, &oa, sizeof(wanted), &wanted,
                                    sizeof(streams), &size, streams);
        CHECK(status == 0 && size == 0, "it has no controls");
    }
    CHECK(strcmp(uids[0], uids[1]) != 0, "two different UIDs");
    CHECK(device_ids[0] != device_ids[1], "two different devices");
}

// ------------------------------------------------------------ sound

// What is "played" at sample t: a value that says which sample it is, and is
// never silence (below zero too).
static Float32 left_at(SInt64 t) { return (Float32)(((t % 9973) + 9973) % 9973 + 1) / 16384.0f; }
static Float32 right_at(SInt64 t) { return -(Float32)(((t % 7919) + 7919) % 7919 + 1) / 16384.0f; }

static Float32 buffer[2 * 70000];

// A part of a sample added to the times given, as a server correcting for
// drift might give them.
static Float64 part_of_a_sample = 0.0;
// Whether the times given are marked valid, as a sound server marks them:
// what is played, and what is heard.
static UInt32 marked = kAudioTimeStampSampleTimeValid;
static UInt32 marked_heard = kAudioTimeStampSampleTimeValid;
// Added to what is "played", to tell one playing of a sample from another.
static Float32 another = 0.0f;

static void play(int n, SInt64 at, UInt32 frames) {
    AudioServerPlugInIOCycleInfo cycle;
    memset(&cycle, 0, sizeof(cycle));
    cycle.mOutputTime.mSampleTime = (Float64)at + part_of_a_sample;
    cycle.mOutputTime.mFlags = marked;
    for (UInt32 f = 0; f < frames; f++) {
        buffer[2 * f] = left_at(at + f) + another;
        buffer[2 * f + 1] = right_at(at + f) - another;
    }
    OSStatus status = D->DoIOOperation(driver, device_ids[n], out_stream[n], 1,
                                       kAudioServerPlugInIOOperationWriteMix, frames, &cycle,
                                       buffer, NULL);
    CHECK(status == 0, "played (%d)", (int)status);
}

// Hears `frames` from sample `at`; says how many frames were what was played
// then (`*sound`) and how many were silence (`*silence`).
static void hear(int n, SInt64 at, UInt32 frames, UInt32* sound, UInt32* silence) {
    AudioServerPlugInIOCycleInfo cycle;
    memset(&cycle, 0, sizeof(cycle));
    cycle.mInputTime.mSampleTime = (Float64)at + part_of_a_sample;
    cycle.mInputTime.mFlags = marked_heard;
    for (UInt32 f = 0; f < 2 * frames; f++) {
        buffer[f] = 99.0f;
    }
    OSStatus status = D->DoIOOperation(driver, device_ids[n], in_stream[n], 2,
                                       kAudioServerPlugInIOOperationReadInput, frames, &cycle,
                                       buffer, NULL);
    CHECK(status == 0, "heard (%d)", (int)status);
    *sound = 0;
    *silence = 0;
    for (UInt32 f = 0; f < frames; f++) {
        if (buffer[2 * f] == left_at(at + f) && buffer[2 * f + 1] == right_at(at + f)) {
            (*sound)++;
        } else if (buffer[2 * f] == 0.0f && buffer[2 * f + 1] == 0.0f) {
            (*silence)++;
        }
    }
}

static void what_is_played_is_heard(void) {
    UInt32 sound, silence;
    CHECK(D->StopIO(driver, device_ids[0], 1) != 0, "stopped though never started");
    CHECK(D->StartIO(driver, device_ids[0], 1) == 0, "started");
    CHECK(D->StartIO(driver, device_ids[0], 2) == 0, "started by a second");
    CHECK(number(device_ids[0], kAudioDevicePropertyDeviceIsRunning,
                 kAudioObjectPropertyScopeGlobal) == 1, "running");
    CHECK(number(device_ids[1], kAudioDevicePropertyDeviceIsRunning,
                 kAudioObjectPropertyScopeGlobal) == 0, "the other device is not");
    CHECK(D->StartIO(driver, device_ids[1], 1) == 0, "the other started");

    Boolean will = false, in_place = false;
    CHECK(D->WillDoIOOperation(driver, device_ids[0], 1, kAudioServerPlugInIOOperationReadInput,
                               &will, &in_place) == 0 && will && in_place, "it reads its input");
    CHECK(D->WillDoIOOperation(driver, device_ids[0], 1, kAudioServerPlugInIOOperationWriteMix,
                               &will, &in_place) == 0 && will && in_place, "it writes the mix");
    CHECK(D->WillDoIOOperation(driver, device_ids[0], 1, kAudioServerPlugInIOOperationMixOutput,
                               &will, &in_place) == 0 && !will, "and nothing else");

    // A sound server that never marks its times as valid (device 2 has seen
    // no mark yet): they are gone by, as other drivers go by them.
    marked = marked_heard = 0;
    play(1, 4000, 256);
    hear(1, 4000, 256, &sound, &silence);
    CHECK(sound == 256, "times never marked are gone by: %u of 256", sound);
    // One that marks what is PLAYED and never what is heard: the heard times
    // are still gone by (each direction has its own marks).
    marked = kAudioTimeStampSampleTimeValid;
    play(1, 4256, 256);
    hear(1, 4000, 512, &sound, &silence);
    CHECK(sound == 512, "played marked, heard never marked: %u of 512", sound);
    // Once it has marked a played time, a played time not marked is no time:
    // nothing is played over what is held — not there, not anywhere.
    marked = 0;
    another = 0.25f;
    play(1, 4000, 512);
    another = 0.0f;
    play(1, 0, 64);
    hear(1, 4000, 512, &sound, &silence);
    CHECK(sound == 512, "an unmarked playing does not go over what is held: %u of 512", sound);
    // And once a heard time was marked, a heard time not marked is silence.
    marked_heard = kAudioTimeStampSampleTimeValid;
    hear(1, 4000, 512, &sound, &silence);
    CHECK(sound == 512, "heard, marked: %u of 512", sound);
    marked_heard = 0;
    hear(1, 4000, 512, &sound, &silence);
    CHECK(silence == 512, "an unmarked hearing after a marked one: silence (%u)", silence);
    marked = marked_heard = kAudioTimeStampSampleTimeValid;
    CHECK(D->StopIO(driver, device_ids[1], 1) == 0, "the other stopped");
    CHECK(D->StartIO(driver, device_ids[1], 1) == 0, "the other started again, empty");

    // The other way round on device 1, before anything else is done with it:
    // heard marked, played never marked — what is played is still taken.
    hear(0, 9000, 128, &sound, &silence);
    CHECK(silence == 128, "nothing played yet: %u silent of 128", silence);
    marked = 0;
    play(0, 9000, 128);
    hear(0, 9000, 128, &sound, &silence);
    CHECK(sound == 128, "heard marked, played never marked: %u of 128", sound);
    marked = kAudioTimeStampSampleTimeValid;
    CHECK(D->StopIO(driver, device_ids[0], 2) == 0, "the second stops");
    CHECK(D->StopIO(driver, device_ids[0], 1) == 0, "the first stops");
    CHECK(D->StartIO(driver, device_ids[0], 1) == 0, "started again, empty");
    CHECK(D->StartIO(driver, device_ids[0], 2) == 0, "and by a second");

    // The sound server's cycle: hear the buffer before now, play the one from
    // now. Sizes of every kind, over three times round the ring.
    const UInt32 sizes[] = {512, 1024, 37, 4096, 480, 1, 2048};
    SInt64 now = 0;
    UInt32 last = 0;
    long heard_frames = 0, wrong = 0;
    for (int k = 0; now < 3 * 65536 + 5000; k++) {
        UInt32 frames = sizes[k % 7];
        if (last > 0) {
            hear(0, now - last, last, &sound, &silence);
            heard_frames += last;
            wrong += last - sound;
        } else {
            hear(0, now - frames, frames, &sound, &silence);
            CHECK(silence == frames, "before anything is played: silence (%u of %u)", silence,
                  frames);
        }
        play(0, now, frames);
        now += frames;
        last = frames;
        // The other device hears nothing of it.
        hear(1, now - frames, frames, &sound, &silence);
        if (silence != frames) {
            wrong++;
        }
    }
    CHECK(wrong == 0 && heard_frames > 3 * 65536,
          "every sample heard as played: %ld wrong of %ld", wrong, heard_frames);

    // Heard a second time, later: the same (reading takes nothing out).
    hear(0, now - 1000, 1000, &sound, &silence);
    CHECK(sound == 1000, "heard again: %u of 1000", sound);
    // What was played longer ago than the ring holds is silence, not other sound.
    hear(0, now - 65536 - 500, 1000, &sound, &silence);
    CHECK(silence == 500 && sound == 500, "older than the ring: %u silent, %u sound", silence,
          sound);
    // Half played, half not yet.
    hear(0, now - 100, 300, &sound, &silence);
    CHECK(sound == 100 && silence == 200, "up to what was played: %u sound, %u silent", sound,
          silence);

    // The player stops; the listener goes on, right round the ring: silence,
    // never what was played a ring ago.
    SInt64 stopped = now;
    long noise = 0;
    for (int k = 0; k < 200; k++) {
        hear(0, now, 512, &sound, &silence);
        noise += 512 - silence;
        now += 512;
    }
    CHECK(noise == 0, "after the player stopped: %ld frames that are not silence", noise);

    // It plays again after the gap: the gap stays silent, the new sound is there.
    play(0, now, 512);
    hear(0, now, 512, &sound, &silence);
    CHECK(sound == 512, "played again: %u of 512", sound);
    hear(0, now - 512, 512, &sound, &silence);
    CHECK(silence == 512, "the gap before it: %u silent of 512", silence);
    hear(0, stopped - 512, 512, &sound, &silence);
    CHECK(silence == 512, "what was played before the gap is gone: %u silent", silence);
    now += 512;

    // A short gap (a cycle the sound server skipped): silence in it, and what
    // was played before it still there for a listener that is behind.
    play(0, now, 512);
    play(0, now + 812, 512);
    hear(0, now, 1324, &sound, &silence);
    CHECK(sound == 1024 && silence == 300, "round a short gap: %u sound, %u silent", sound,
          silence);
    hear(0, now, 512, &sound, &silence);
    CHECK(sound == 512, "before the short gap: %u of 512", sound);
    hear(0, now + 512, 300, &sound, &silence);
    CHECK(silence == 300, "the short gap itself: %u silent of 300", silence);
    now += 1324;

    // Time gone back INSIDE what is held: nothing of the time before is
    // heard, on either side of what is played now.
    play(0, now, 1024);
    play(0, now + 256, 128);
    hear(0, now + 128, 256, &sound, &silence);
    CHECK(silence == 128 && sound == 128, "time back inside: %u silent, %u sound", silence, sound);
    hear(0, now + 384, 640, &sound, &silence);
    CHECK(silence == 640, "and nothing after it of the time before: %u silent of 640", silence);
    now += 1024;

    // Times that are a part of a sample off, on both sides of zero, and
    // times that are no times at all.
    part_of_a_sample = 0.3;
    play(0, now, 256);
    part_of_a_sample = -0.3;
    hear(0, now, 256, &sound, &silence);
    CHECK(sound == 256, "a part of a sample off: %u of 256", sound);
    part_of_a_sample = 0.0 / 0.0;
    hear(0, now, 256, &sound, &silence);
    CHECK(silence == 256, "a time that is not a number: silence (%u)", silence);
    play(0, now, 256);
    part_of_a_sample = 1e300;
    play(0, now, 256);
    hear(0, now, 256, &sound, &silence);
    CHECK(silence == 256, "a time beyond counting: silence (%u)", silence);
    part_of_a_sample = 0.0;
    hear(0, now, 256, &sound, &silence);
    CHECK(sound == 256, "and what was played at real times is untouched: %u", sound);
    now += 256;

    // A sample time gone back (the sound server starting its count again).
    play(0, 1000, 256);
    hear(0, 1000, 256, &sound, &silence);
    CHECK(sound == 256, "after time went back: %u of 256", sound);
    hear(0, now - 512, 512, &sound, &silence);
    CHECK(silence == 512, "and nothing of the time before: %u silent", silence);

    // More in one go than the ring holds: its end is kept, nothing is overrun.
    play(0, 200000, 65536 + 100);
    hear(0, 200000 + 100, 65536, &sound, &silence);
    CHECK(sound == 65536, "a buffer longer than the ring: %u heard", sound);
    hear(0, 200000, 100, &sound, &silence);
    CHECK(silence == 100, "its first hundred are not kept: %u silent", silence);

    // Sample times below zero (the first cycle's input).
    hear(0, -700, 512, &sound, &silence);
    CHECK(silence == 512, "before zero: silence");

    // One of two stops: still running. Both stop, it starts again: empty.
    CHECK(D->StopIO(driver, device_ids[0], 1) == 0, "one stops");
    CHECK(number(device_ids[0], kAudioDevicePropertyDeviceIsRunning,
                 kAudioObjectPropertyScopeGlobal) == 1, "still running for the other");
    hear(0, 200000 + 100, 512, &sound, &silence);
    CHECK(sound == 512, "and what was played is still there");
    CHECK(D->StopIO(driver, device_ids[0], 2) == 0, "the other stops");
    CHECK(number(device_ids[0], kAudioDevicePropertyDeviceIsRunning,
                 kAudioObjectPropertyScopeGlobal) == 0, "not running");
    CHECK(D->StopIO(driver, device_ids[0], 2) != 0, "stopped once too often");
    CHECK(D->StartIO(driver, device_ids[0], 1) == 0, "started again");
    hear(0, 200000 + 100, 512, &sound, &silence);
    CHECK(silence == 512, "a new start hears nothing of the last: %u silent", silence);
    CHECK(D->StopIO(driver, device_ids[0], 1) == 0, "stopped");
    CHECK(D->StopIO(driver, device_ids[1], 1) == 0, "the other stopped");

    // A stream of the other device, or no stream at all, is refused.
    AudioServerPlugInIOCycleInfo cycle;
    memset(&cycle, 0, sizeof(cycle));
    CHECK(D->DoIOOperation(driver, device_ids[0], in_stream[1], 1,
                           kAudioServerPlugInIOOperationReadInput, 16, &cycle, buffer, NULL) != 0,
          "another device's stream");
    CHECK(D->DoIOOperation(driver, 99, in_stream[0], 1, kAudioServerPlugInIOOperationReadInput,
                           16, &cycle, buffer, NULL) != 0, "no such device");
}

// The clock: sample 0 at the start, then a time every 16384 samples, at
// 48000 samples a second of the Mac's own clock.
static void the_clock_is_the_macs(void) {
    mach_timebase_info_data_t base;
    mach_timebase_info(&base);
    Float64 ticks_a_second = 1e9 * (Float64)base.denom / (Float64)base.numer;
    UInt64 before = mach_absolute_time();
    CHECK(D->StartIO(driver, device_ids[1], 1) == 0, "started");
    UInt64 after = mach_absolute_time();
    Float64 sample0 = -1, sample = -1;
    UInt64 host0 = 0, host = 0, seed0 = 0, seed = 1;
    CHECK(D->GetZeroTimeStamp(driver, device_ids[1], 1, &sample0, &host0, &seed0) == 0, "a time");
    CHECK(sample0 == 0.0 && host0 >= before && host0 <= after,
          "sample 0 is the moment it started");
    usleep(1100 * 1000);
    UInt64 asked_at = mach_absolute_time();
    CHECK(D->GetZeroTimeStamp(driver, device_ids[1], 1, &sample, &host, &seed) == 0, "a time");
    UInt64 now = mach_absolute_time();
    Float64 elapsed = (Float64)(now - host0) / ticks_a_second;
    Float64 periods = sample / 16384.0;
    Float64 at_least = (Float64)(UInt64)((Float64)(asked_at - host0) / ticks_a_second * 48000.0 / 16384.0);
    Float64 at_most = (Float64)(UInt64)(elapsed * 48000.0 / 16384.0);
    CHECK(periods == (Float64)(UInt64)periods && periods >= 3.0 && periods >= at_least &&
              periods <= at_most,
          "after %.3f s the last time given is sample %.0f", elapsed, sample);
    CHECK(host <= now && (Float64)(now - host) < ticks_a_second * 16384.0 / 48000.0,
          "it is the last period's start");
    Float64 rate = sample / ((Float64)(host - host0) / ticks_a_second);
    CHECK(rate > 47999.99 && rate < 48000.01, "%.4f samples a second", rate);
    CHECK(seed == seed0, "one run of time");
    CHECK(D->StartIO(driver, device_ids[1], 2) == 0, "a second joins");
    UInt64 host_joined = 0, seed_joined = 0;
    Float64 sample_joined = -1;
    D->GetZeroTimeStamp(driver, device_ids[1], 2, &sample_joined, &host_joined, &seed_joined);
    CHECK(seed_joined == seed0 && sample_joined >= sample, "a second joining changes no time");
    CHECK(D->StopIO(driver, device_ids[1], 2) == 0, "the second stops");
    // Asked again at once: the same time (it never goes back, never jumps).
    Float64 again = -1;
    UInt64 host_again = 0;
    D->GetZeroTimeStamp(driver, device_ids[1], 1, &again, &host_again, &seed);
    CHECK(again >= sample && (again > sample) == (host_again > host), "it does not go back");
    CHECK(D->StopIO(driver, device_ids[1], 1) == 0, "stopped");
    // A new start is a new run of time: the clock says so by its seed.
    CHECK(D->StartIO(driver, device_ids[1], 1) == 0, "started again");
    D->GetZeroTimeStamp(driver, device_ids[1], 1, &sample, &host, &seed);
    CHECK(seed > seed0 && sample == 0.0 && host == seed, "a new start, a new seed: its own time");
    CHECK(D->StopIO(driver, device_ids[1], 1) == 0, "stopped");
}

// The clock asked while the device is stopped and started over and over on
// another thread: every answer is of ONE start — its sample 0 at its seed,
// every later time a whole number of periods after it — and the seed never
// goes back.
static _Atomic int restarting;

static void* restarts(void* nothing) {
    while (atomic_load(&restarting)) {
        D->StartIO(driver, device_ids[1], 7);
        D->StopIO(driver, device_ids[1], 7);
    }
    return nothing;
}

static void the_clock_is_of_one_start_whenever_it_is_asked(void) {
    mach_timebase_info_data_t base;
    mach_timebase_info(&base);
    Float64 ticks_a_period = 1e9 * (Float64)base.denom / (Float64)base.numer / 48000.0 * 16384.0;
    pthread_t thread;
    atomic_store(&restarting, 1);
    pthread_create(&thread, NULL, restarts, NULL);
    long mixed = 0, back = 0, starts = 0;
    UInt64 last_seed = 0;
    for (long n = 0; n < 2000000; n++) {
        Float64 sample = -1;
        UInt64 host = 0, seed = 0;
        D->GetZeroTimeStamp(driver, device_ids[1], 7, &sample, &host, &seed);
        Float64 periods = sample / 16384.0;
        if (periods != (Float64)(UInt64)periods ||
            host != seed + (UInt64)(periods * ticks_a_period)) {
            mixed++;
        }
        if (seed < last_seed) {
            back++;
        }
        if (seed != last_seed) {
            starts++;
        }
        last_seed = seed;
    }
    atomic_store(&restarting, 0);
    pthread_join(thread, NULL);
    CHECK(mixed == 0, "%ld answers were not of one start", mixed);
    CHECK(back == 0, "the seed went back %ld times", back);
    CHECK(starts > 100, "only %ld starts were seen while it was asked", starts);
}

int main(int argc, char** argv) {
    if (argc != 2) {
        printf("host_test <path to NidaAudio.driver>\n");
        return 2;
    }
    CFStringRef path = CFStringCreateWithCString(NULL, argv[1], kCFStringEncodingUTF8);
    CFURLRef url = CFURLCreateWithFileSystemPath(NULL, path, kCFURLPOSIXPathStyle, true);
    CFPlugInRef plugin = CFPlugInCreate(NULL, url);
    if (plugin == NULL) {
        printf("FAILED: %s is not a plug-in that loads\n", argv[1]);
        return 1;
    }
    CFArrayRef factories =
        CFPlugInFindFactoriesForPlugInTypeInPlugIn(kAudioServerPlugInTypeUUID, plugin);
    if (factories == NULL || CFArrayGetCount(factories) != 1) {
        printf("FAILED: Info.plist names no one factory for a sound driver\n");
        return 1;
    }
    CFUUIDRef factory = (CFUUIDRef)CFArrayGetValueAtIndex(factories, 0);
    IUnknownVTbl** unknown =
        (IUnknownVTbl**)CFPlugInInstanceCreate(NULL, factory, kAudioServerPlugInTypeUUID);
    if (unknown == NULL) {
        printf("FAILED: the factory made nothing\n");
        return 1;
    }
    void* asked = NULL;
    HRESULT result = (*unknown)->QueryInterface(
        unknown, CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID), &asked);
    CHECK(result == S_OK && asked != NULL, "it is a sound driver");
    if (asked == NULL) {
        return 1;
    }
    driver = (AudioServerPlugInDriverRef)asked;
    void* other = (void*)1;
    CHECK((*unknown)->QueryInterface(unknown, CFUUIDGetUUIDBytes(kAudioServerPlugInTypeUUID),
                                     &other) == E_NOINTERFACE && other == NULL,
          "and nothing it is not");
    (*unknown)->Release(unknown);
    CHECK(D->Initialize(driver, &the_host) == 0, "initialized");

    the_three_questions_agree();
    the_devices_are_as_said();
    what_is_played_is_heard();
    the_clock_is_the_macs();
    the_clock_is_of_one_start_whenever_it_is_asked();

    if (failed > 0) {
        printf("%d of %d checks FAILED\n", failed, checks);
        return 1;
    }
    printf("every check passed (%d)\n", checks);
    return 0;
}
